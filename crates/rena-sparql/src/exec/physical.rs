//! 物理算子 + 计划生成 + 执行分发（批 D T4，ADR-D4 基础上）
//!
//! - `plan`：Algebra→物理计划直译（v1 无优化——T5 接优化器；BGP 内模式按序折叠为
//!   IndexNestedLoop 二元 join，WCOJ 是 v3，ADR-D7）；
//! - `execute`：volcano 迭代器模型的 v1 简化——各算子物化为 `Vec<Bindings>` 再传递
//!   （pull 式流式化留待后续批次，接口已按算子树分层）。
//! - `execute_scan`：IndexScan 执行，支持把外层已绑定行作为 s/p/o 过滤条件下推
//!   `Graph::quads`（IndexNestedLoop 的"索引"语义，功能详细设计 §3.2）。
//!
//! 批 J T1（ADR-J1）：`eval_expr` 由 `Option<Term>` 改造为 `Result<Term, ExprError>`
//! 两分层——`UnknownFunction` 为查询级静态性错误（eval_filter/Extend/COALESCE/聚合
//! 均不回落，向上传播）；值类型错误保持现状（FILTER→false、BIND→不绑定、聚合→
//! 该行跳过、COALESCE→回落下一候选）。`execute` 相应返回 `Result<Vec<Bindings>,
//! ExprError>`，在 `exec::execute_algebra_full` 边界映射为 `QueryError::Eval`。

use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::error::{ExprError, QueryError};
use crate::exec::guard::{
    estimate_bindings_bytes, estimate_rows_bytes, MemoryScopeGuard, TrackedRows,
};
use crate::exec::legacy::{object_filter, subject_filter};
use crate::exec::numtower::{is_integer_lexical, Decimal};
use crate::exec::{join, ppr, service, Bindings};
use num_bigint::BigInt;
use num_traits::{Signed, Zero};
use regex::Regex;
use rena_rdf::datetime::DateTime;
use rena_rdf::term::{normalize_datatype, Literal, NamedNode, Quad, Term};
use rena_storage::hnsw::{HnswIndex, HnswParams};
use rena_storage::{Graph, ResolvedGraphId, ResolvedGraphPred};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

/// XSD 数据类型 IRI（聚合/四则/布尔结果标注用；批 J T1 扩展至 cast 6 + dateTime）
pub(crate) const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
pub(crate) const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
pub(crate) const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
pub(crate) const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_FLOAT: &str = "http://www.w3.org/2001/XMLSchema#float";
pub(crate) const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
pub(crate) const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
const XSD_DAYTIME_DURATION: &str = "http://www.w3.org/2001/XMLSchema#dayTimeDuration";

/// 批 AD（ADR-AD1）：rena:knn 属性函数谓语（精确 kNN·其一——暴力扫描基线，
/// HNSW/SPANN 属后续批次）；宾语 = 字面量 "v1,v2,...|k"（查询向量 + top-k）
pub(crate) const RENA_KNN: &str = "https://rena.dev/fn#knn";
/// 批 AD：向量承载谓语——(node, rena:embedding, "f1,f2,..."^^simple) 存量三元组。
/// 批 AH：常量单源化——引用 rena-storage hnsw 模块常量（值不变，精确路径
/// 行为零变化；storage/查询面两侧零漂移）
pub(crate) const RENA_EMBEDDING: &str = rena_storage::hnsw::RENA_EMBEDDING;
/// 批 AD：kNN 输出 score 变量名（欧氏距离，升序 top-k 已取）——宾语位参数
/// 字面量形态下 score 无独立变量位，约定输出名（其二批次 collection 语法
/// 扩展 `(?node ?score) rena:knn (...)` 后废）
pub(crate) const RENA_KNN_SCORE_VAR: &str = "rena_score";
/// 批 AH（ADR-AH1）：rena:knn_ann 近似 kNN 属性函数谓语（向量·其二——HNSW
/// 索引路径，rena-storage hnsw 模块）；宾语 = 字面量 "v1,v2,...|k|ef"
/// （ef 段可缺省 = RENA_KNN_ANN_DEFAULT_EF）
pub(crate) const RENA_KNN_ANN: &str = "https://rena.dev/fn#knn_ann";
/// 批 AH：knn_ann 缺省 ef（与 HnswParams::default ef_search 单值对齐——
/// 批 AK ADR-AK1 复测调参后 = 300〔200 时启发式 dim=64/N=10k 格 0.9800 <
/// 0.99 预注册阈〕，调参过程见台账 batchAK §1）
pub(crate) const RENA_KNN_ANN_DEFAULT_EF: usize = 300;

/// 批 AQ（ADR-AQ3）：rena:score 神经打分属性函数谓语——`?node rena:score
/// "name@version"`（宾语字面量 = 模型标识；输出 ?node + ?rena_score **降序**
/// ——score 高=好，与 knn 距离升序〔近=好〕口径相反，ADR-AQ3 裁决）
pub(crate) const RENA_SCORE: &str = "https://rena.dev/fn#score";

/// 批 BS（ADR-BS7）：rena:bestCandidate 自演化置信度属性函数谓语——
/// `?obj rena:bestCandidate "S_IRI|P_IRI"`（多候选不覆盖语义的查询面：
/// 在挂 oag:confidence 注解的候选值中取最高分单行输出，P2 #16 置信度模型）
pub(crate) const RENA_BEST_CANDIDATE: &str = "https://rena.dev/fn#bestCandidate";
/// 批 BS（ADR-BS9）：置信度注解谓语——oag: 命名空间词汇表单源在 rena-oag
/// vocab.rs（此处字面量镜像，rena-sparql 不依赖 rena-oag——红线 10「oag 不
/// 进查询路径」同 RENA_EMBEDDING 先例，两注释互指防漂移）
pub(crate) const OAG_CONFIDENCE: &str = "https://rena.dev/oag#confidence";
/// 批 BS：rdf:reifies 谓语——RDF 1.2 annotation 形态 `:s :p :o {| :conf
/// 0.9 |}` 装载产物 `_:r rdf:reifies <<(s p o)>>` 的反查锚
pub(crate) const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

/// 批 AK（ADR-AK3）：HNSW 索引注入解析器形态——(图上下文, 维度) → 跨查询
/// 共享索引；None = 本次不可供（算子回退内建惰性路径）。rena-sparql 不依赖
/// 装配层类型（闭包注入，fuseki AppState per-dataset 缓存装配点在 routes.rs
/// ExecConfig 组装处）——同 custom_fn（ADR-R10）注入模式
/// 批 CE Wave 2b（P3 #14）：(图, 字段 IRI, 维度) 三键——字段 =
/// 承载谓语（复合向量键 (NodeId, FieldId) 的 FieldId 落地形态；
/// 缺省字段 = rena:embedding，单字段形态零退化）
pub type HnswIndexProvider =
    dyn Fn(&GraphName, &str, usize) -> Option<std::sync::Arc<HnswIndex<Term>>>;

/// 批 AQ（ADR-AQ4）：打分失败策略两态（深查 §6.2——**绝不静默换语义**：
/// 神经语义静默变化比查询失败更难排查，红线 6 精神）。rena-sparql 侧镜像
/// （rena-neurosym `circuit::ScoreFailurePolicy` 同语义——两 crate 无依赖边
/// 〔红线 10 方向：neurosym 装配在 fuseki/测试侧〕，装配层负责变体映射，
/// ADR-AQ4 台账在册）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScoreFailurePolicy {
    /// 显式失败（默认）：scorer 错误/超时/契约违反 → 查询错误（Eval → 500）
    Error,
    /// 降级符号路径：候选**原序**返回 + `?rena_score` 不绑定（观测标注 =
    /// 装配侧 stats.degraded，ADR-AQ4）
    DegradeToSymbolic,
}

/// 批 AQ（ADR-AQ3）：批量打分闭包形态——候选节点切片（图内容首见序）→
/// 每候选 [0,1] 分；Err = 失败原因（调用方按失败策略处理，ADR-AQ4）
pub type ScoreCall = dyn Fn(&[Term]) -> Result<Vec<f64>, String> + Send + Sync;

/// 批 AQ（ADR-AQ3）：神经打分句柄——ScoreResolver 解析产物。rena-sparql
/// 不依赖 rena-neurosym 类型（依赖方向相反——NeuralScorer 适配为此闭包
/// 形态的装配点在 fuseki/测试侧；同批 AK embedding_index 注入模式）。
/// **条数契约**：call 返回分数条数必须等于候选条数（langchain4j ensureEq
/// 同款包装层校验，深查 §2.1——算子执行期校验，违反按失败策略处理）
pub struct ScoreHandle {
    /// 批量打分闭包（NaN/越界由算子钳制——深查 §6.1）
    pub call: std::sync::Arc<ScoreCall>,
    /// 失败策略（ADR-AQ4）
    pub on_failure: ScoreFailurePolicy,
    /// 算子级软限毫秒（0 = 无限）：分批调用间 + 全部完成后 elapsed 检查
    /// （WallInstant 同款 wasm 假钟退化口径）——std 同步调用无从强杀在途
    /// 调用（ADR-AQ1 同步签名裁决），超限按失败策略处理
    pub timeout_ms: u64,
    /// 单批候选上限（算子按此分批摊销调用——max_batch 批量一等公民思想的
    /// 算子层落地，深查 §10.2.1；0 视作 1）
    pub max_batch: usize,
    /// 单查询候选总数上限（0 = 无限；超限截断——深查 §10.2.1 预算硬闸
    /// v2 取 truncate 策略，EXPLAIN/结果元数据标注归 v3）
    pub max_candidates: usize,
}

/// 批 AQ（ADR-AQ3）：打分解析器——"name@version" → 句柄；None = 未注册
/// （算子 ScorerNotFound **报错不静默退化**，深查 §6.1「无可用 scorer」行）
pub type ScoreResolver = dyn Fn(&str) -> Option<std::sync::Arc<ScoreHandle>> + Send + Sync;

/// 批 BB（ADR-BB3）：单次 scorer 调用批的运行时记录（EXPLAIN ANALYZE 面）
#[derive(Debug, Clone)]
pub struct ScoreCallRecord {
    /// 模型标识（ScoreScan/ScorePipe 的 model 字段）
    pub model: String,
    /// 本批候选数
    pub candidates: usize,
    /// 本批耗时毫秒
    pub elapsed_ms: f64,
}

/// 批 BB（ADR-BB3）：查询级 scorer 调用统计收集槽——ExecConfig.score_stats_sink
/// 注入（None = 零开销现状）；ScoreScan/ScorePipe 逐调用批记录。消费方 =
/// explain_analyze（执行后读）；装配层可另行读做观测。**Mutex 承载**：
/// ExecConfig 经 fuseki async 执行面跨线程共享需 Send+Sync（执行器单线程
/// 无争用——锁开销可忽略；RefCell 形态被 clippy arc_with_non_send_sync 拒）
#[derive(Debug, Default)]
pub struct ScoreExecStats {
    inner: std::sync::Mutex<Vec<ScoreCallRecord>>,
}

impl ScoreExecStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record(&self, model: &str, candidates: usize, elapsed_ms: f64) {
        self.inner
            .lock()
            .expect("score stats lock")
            .push(ScoreCallRecord {
                model: model.to_string(),
                candidates,
                elapsed_ms,
            });
    }

    /// 读全部批记录（按模型聚合的汇总由消费方组装）
    pub fn records(&self) -> Vec<ScoreCallRecord> {
        self.inner.lock().expect("score stats lock").clone()
    }
}

/// 批 AH（ADR-AH3）：knn_ann 查询级惰性索引缓存——plan 期建空槽挂算子，
/// 首次执行物化 HnswIndex、后续执行（join 右支逐左行重入等）Rc 共享直取
/// （同批 Q2 union_view「查询级缓存」先例；ExecCtx 加字段不可行——装配点
/// exec/mod.rs 不在本批边界，且算子级缓存天然一算子一份）。
/// 批 AK（ADR-AK3）：槽位二态化——内建物化（Owned）或注入共享索引
/// （Shared 零拷贝，跨查询复用路径）；每查询至多一次解析/建库，join 重入
/// 共享同槽（行为不变路径 = Owned，逐字保留）。IndexRef pub = 类型可见性
/// 要求（PhysicalOp 公开字段的承载类型），构造面仍限本模块（plan 期空槽）
#[derive(Debug)]
pub enum IndexRef {
    /// 算子内建惰性物化（批 AH 既有路径）
    Owned(Box<HnswIndex<Term>>),
    /// ExecConfig 注入的跨查询共享索引（fuseki AppState 缓存直引）
    Shared(std::sync::Arc<HnswIndex<Term>>),
}

impl IndexRef {
    fn index(&self) -> &HnswIndex<Term> {
        match self {
            Self::Owned(i) => i,
            Self::Shared(a) => a,
        }
    }
}

pub type KnnAnnCacheKey = (u8, String, bool, bool, String, usize);
pub type KnnAnnCache = std::rc::Rc<std::cell::RefCell<HashMap<KnnAnnCacheKey, IndexRef>>>;

/// 物理算子（20 变体，与 GraphPattern 算子一一对应 + PathScan/BackfillGraphVar/Empty 落地形态
/// + 批 AD KnnScan / 批 AH KnnAnnScan / 批 AO PprScan 属性函数叶子）
///
/// Clone 为手写迭代实现（见下方 impl）——与 GraphPattern 同源（批 K T1，
/// Debt #56 根治扩面）：Join-left 链（平铺 BGP 折叠）深链克隆防栈溢出。
// 批 CE（P2 #17）：Leapfrog 变体（atoms+var_order 双 Vec）推高最大变体尺寸——
// 枚举克隆为手写迭代式且变体构造非热路径，装箱不抵收益（批 AI large_enum
// 注记豁免先例）
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum PhysicalOp {
    IndexScan {
        pattern: TriplePattern,
        graph: GraphName,
    },
    /// `#151`: 64-bit 保序标量区间扫描算子（由 `rewrite_range_scans` 将可下推合取 `FILTER` 与单谓词 `IndexScan` 融合；
    /// 运行期按 `concrete_target_graph` + `inspect_pred_object_tags` 编译器转 `{ outer, inner }` 并守 `Shell`/`residual`）
    IndexRangeScan {
        pattern: TriplePattern,
        graph: GraphName,
        target_var: String,
        constraints: Vec<crate::exec::range_pushdown::ScalarRangeConstraint>,
        residual: Option<Expr>,
        filter_graph: GraphName,
    },
    /// 批 AD（ADR-AD1）：精确 kNN 属性函数叶子算子——谓语位 rena:knn 的 BGP
    /// 模式在 plan_pattern 路由至此；暴力扫描 rena:embedding 存量向量取 top-k
    KnnScan {
        node_var: String,
        query_vec: Vec<f64>,
        k: usize,
        graph: GraphName,
        /// 批 CE Wave 2b（P3 #14）：向量字段 IRI（承载谓语；缺省
        /// rena:embedding——(NodeId, FieldId) 复合键的 FieldId 落地形态）
        field: String,
    },
    /// 批 AH（ADR-AH1/AH3）：近似 kNN 属性函数叶子算子——谓语位 rena:knn_ann
    /// 的 BGP 模式路由至此；rena:embedding 存量向量经惰性 HnswIndex
    ///（rena-storage hnsw 模块）取近似 top-k，score 约定输出 ?rena_score
    /// 同批 AD；cache = 查询级索引缓存（plan 期空槽，首执行物化）
    KnnAnnScan {
        node_var: String,
        query_vec: Vec<f64>,
        k: usize,
        ef: usize,
        graph: GraphName,
        /// 批 CE Wave 2b（P3 #14）：向量字段 IRI（承载谓语）
        field: String,
    },
    /// 批 AO（ADR-AO2）：PPR 属性函数叶子算子——谓语位 rena:ppr 的 BGP 模式
    /// 路由至此；查询期物化无向化邻接 + 幂迭代（damping 缺省 0.5/tol 1e-4/
    /// itermax 100/dangling 均匀回补——ppr.rs 算法单源），输出 ?node +
    /// ?rena_score（归一分**降序**——与 knn 距离升序口径相反）。v2 无查询级/
    /// 跨查询缓存（查询期物化 O(m)/执行——join 重入同重建，常驻缓存 = 深查
    /// §4.1 选项 B / PoC 2 归 v3 §10.3）
    PprScan {
        node_var: String,
        seeds: Vec<String>,
        seed_var: Option<String>,
        damping: f64,
        /// 批 BA（ADR-BA1）：谓语白名单——Some 时邻接物化只吃谓语 ∈ 白名单的
        /// 边（批 AW F1 字面量稀释缓解）；None = 全谓语（现状逐字不变）
        preds: Option<Vec<String>>,
        graph: GraphName,
    },
    /// Issue #138 / #137 §8.B：单请求 knn_ann -> ppr 管道算子（PprPipe）——
    /// `input` 产出的 `seed_var` IRI 集直接作为种子传入 PPR 扩散，避免两次独立 HTTP 往返。
    PprPipe {
        input: Box<PhysicalOp>,
        node_var: String,
        seed_var: String,
        damping: f64,
        preds: Option<Vec<String>>,
        graph: GraphName,
    },
    /// 批 AQ（ADR-AQ3）：rena:score 神经打分属性函数叶子算子——谓语位
    /// rena:score 的 BGP 模式路由至此；图内全部主语节点（首见序去重）经
    /// ExecConfig 注入的 ScoreResolver 批量打分，输出 ?node + ?rena_score
    ///（**降序**——score 高=好，ADR-AQ3 裁决）。模式 A 完整「BGP 候选流
    /// 打分」归 v3 优化器接线（深查 §10.4 本就写「手工计划」——叶算子即
    /// 最小手工计划，ADR-AQ3 形态裁决）
    ScoreScan {
        node_var: String,
        model: String,
        graph: GraphName,
    },
    /// 批 BS（ADR-BS7）：rena:bestCandidate 自演化置信度属性函数叶子算子——
    /// 谓语位 rena:bestCandidate 的 BGP 模式路由至此；给定 (s,p) 扫描 RDF 1.2
    /// annotation 置信度注解（`_:r rdf:reifies <<(s p o)>>` + `_:r
    /// oag:confidence c`），候选值按最高 confidence 单行输出（?obj +
    /// ?rena_score = confidence）；无任何带注解候选 = 零行（fail-closed 不
    /// 静默回退无置信度值——多候选不覆盖语义，P2 #16 置信度模型）
    BestCandidateScan {
        node_var: String,
        subject: NamedNode,
        predicate: NamedNode,
        graph: GraphName,
    },
    /// 批 AZ（ADR-AZ1）：模式 A 候选流非叶算子——Join(L, ScoreScan) 的计划期
    /// 等价改写形态（rewrite_score_joins 摘出 Join 脊柱内恰一个 ScoreScan
    /// 而来，非 plan_pattern 路由产物）。消费符号侧 input 流：仅对候选
    /// （input 行 node ∩ 图内候选集，或未绑定行的全候选）批量打分并附加
    /// `?rena_score`——打分数 c′ ≤ N 恒不劣（ADR-AZ1 恒改写裁决）；join
    /// 语义逐字复刻（node ∈ 候选集过滤 / ?rena_score 冲突词法等值 /
    /// 未绑定行笛卡尔路径，ADR-AZ2）
    ScorePipe {
        input: Box<PhysicalOp>,
        node_var: String,
        model: String,
        graph: GraphName,
    },
    Join {
        left: Box<PhysicalOp>,
        right: Box<PhysicalOp>,
        algorithm: join::JoinAlgorithm,
    },
    LeftJoin {
        left: Box<PhysicalOp>,
        right: Box<PhysicalOp>,
        expr: Option<Expr>,
        /// 活动图上下文（批 J T2）：plan_with_graph 下推的图；执行期 expr 求值
        /// 经影子 ctx 携带（EXISTS 活动图传播）
        graph: GraphName,
    },
    Union(Box<PhysicalOp>, Box<PhysicalOp>),
    Minus {
        left: Box<PhysicalOp>,
        right: Box<PhysicalOp>,
        /// 图上下文（批 J T2）：GRAPH ?g 的图变量在 MINUS 共享变量判定中不并入
        /// 共享变量集合（W3C graph-minus 锚；SPARQL §18.2.2.6：图变量是 GRAPH
        /// 算子级绑定，内层模式求值行不含图变量）
        graph: GraphName,
    },
    /// Issue `#145`: W3C §18.6 安全半连接物理算子（不变量 I-4：绝不输出 right 独占槽位）
    SemiJoin {
        left: Box<PhysicalOp>,
        right: Box<PhysicalOp>,
        keys: Vec<Variable>,
        graph: GraphName,
    },
    /// Issue `#145`: W3C §18.6 安全反半连接物理算子（不变量 I-4：绝不输出 right 独占槽位）
    AntiJoin {
        left: Box<PhysicalOp>,
        right: Box<PhysicalOp>,
        keys: Vec<Variable>,
        graph: GraphName,
    },
    Filter {
        input: Box<PhysicalOp>,
        expr: Expr,
        /// 活动图上下文（批 J T2）：plan_with_graph 下推的图；执行期 expr 求值
        /// 经影子 ctx 携带（EXISTS 活动图传播，W3C exists03 锚）
        graph: GraphName,
    },
    Extend {
        input: Box<PhysicalOp>,
        var: Variable,
        expr: Expr,
        /// 活动图上下文（批 J T2）：同 Filter——BIND 表达式内 EXISTS 按活动图求值
        graph: GraphName,
    },
    Values {
        vars: Vec<Variable>,
        rows: Vec<Vec<Option<Term>>>,
    },
    Group {
        input: Box<PhysicalOp>,
        group_vars: Vec<Variable>,
        aggregations: Vec<(Variable, AggExpr)>,
    },
    Project {
        input: Box<PhysicalOp>,
        projection: Vec<Variable>,
    },
    Distinct(Box<PhysicalOp>),
    /// REDUCED（v1 简化：不去重，直接透传——规范允许 REDUCED 保留重复）
    Reduced(Box<PhysicalOp>),
    OrderBy {
        input: Box<PhysicalOp>,
        conditions: Vec<(Expr, bool)>, // bool = asc
    },
    Slice {
        input: Box<PhysicalOp>,
        start: usize,
        length: Option<usize>,
    },
    /// 批 CE-A1（ADR-CE2）：endpoint 保留 AST TermPat 形态（变量端点
    /// `SERVICE ?ep` 逐外层行解析——W3C service5 锚）；inner 执行期序列化
    /// 回 SPARQL 文本经注入 ServiceExecutor 远端求值
    Service {
        silent: bool,
        endpoint: TermPat,
        inner: Box<PhysicalOp>,
    },
    PathScan {
        subject: TermPat,
        path: PathExpr,
        object: TermPat,
        graph: GraphName,
    },
    /// GRAPH 边界图变量回填（批 J T5 评审 M-1）：子查询投影裁剪外层 GRAPH ?g 时，
    /// Enumerate 扫描以隐藏变量携带逐图图名（内层 ?g 自由变量匹配不被预绑定干扰，
    /// M-4 语义），本算子把隐藏变量改名回填为外层图变量并移除隐藏变量——
    /// §18.2.2.6 eval(GRAPH var(P), D) = { μ ∪ {var:i} | i∈D, μ∈eval(P, D[G(i)]) }
    BackfillGraphVar {
        input: Box<PhysicalOp>,
        /// 外层图变量（回填目标）
        var: Variable,
        /// Enumerate 扫描携带的图身份隐藏变量（回填源）
        hidden: Variable,
    },
    /// 批 CE-A1（P2 #17 移门回拉，ADR-D7 占位兑现）：WCOJ 多路 join 算子——
    /// plan_bgp 环形识别（optimize::ring GYO 残余 ≥3 原子）+ AGM×4 严格路由
    /// 产物。执行 = 真 LFTJ（逐变量 leapfrog 交，各原子按环变量序投影出
    /// 排序去重值集 + 二分 seek）；结果集与二元 join 链逐字一致由
    /// SPQ-285~290 对拍锁。真叶（无 input 子树）
    Leapfrog {
        /// 环上原子（GYO 残余环核；悬垂原子不在内——由 plan_bgp 折叠回二元链）
        atoms: Vec<TriplePattern>,
        /// 环上变量序（度降序、同度字典序——ring::detect_ring 钉版）
        var_order: Vec<Variable>,
        /// 图上下文（GRAPH 命名图内环路由随字段贯穿，SPQ-289）
        graph: GraphName,
    },
    /// Identity solutions for an empty pattern in each existing selected named graph.
    GraphNames {
        graph: GraphName,
    },
    /// 原生层已物化的图内逐图执行边界：先校验图是否在当前数据集，再将
    /// active_default_graph 固定为该图并执行内层算子（Subquery/Values/Project 等）
    ForEachGraph {
        graph: GraphName,
        inner: Box<PhysicalOp>,
    },
    Empty,
}

/// 批 K T1（ADR-K1 扩面，Debt #56 根治）：手写迭代 Clone，与 GraphPattern 同款
/// ——derive 递归克隆在左深链（Filter/Extend 链、平铺 BGP 折叠的 Join-left 链）
/// 上栈溢出。六脊柱形态 {Filter, Extend, Join-left, Union-left, Minus-left,
/// LeftJoin-left} while-let 沿 input/left 下行收帧（右支急切克隆，递归有界：
/// 右支深链需 braced 右嵌套 = parser 组嵌套 MAX_PARSE_DEPTH=128 封顶），脊柱底
/// 叶臂递归克隆（Group/Project/Slice/Service/BackfillGraphVar 内层链经子查询/
/// 组嵌套封顶有界），`.rev()` 自底向上重建——与 derive 逐字段复制语义逐字等价。
impl Clone for PhysicalOp {
    fn clone(&self) -> Self {
        enum Frame<'a> {
            Filter {
                expr: &'a Expr,
                graph: &'a GraphName,
            },
            Extend {
                var: &'a Variable,
                expr: &'a Expr,
                graph: &'a GraphName,
            },
            JoinRight {
                right: PhysicalOp,
                algorithm: join::JoinAlgorithm,
            },
            UnionRight(PhysicalOp),
            MinusRight {
                right: PhysicalOp,
                graph: &'a GraphName,
            },
            LeftJoinRight {
                right: PhysicalOp,
                expr: Option<Expr>,
                graph: &'a GraphName,
            },
            SemiJoinRight {
                right: PhysicalOp,
                keys: &'a [Variable],
                graph: &'a GraphName,
                anti: bool,
            },
        }
        let mut spine: Vec<Frame> = Vec::new();
        let mut tail = self;
        loop {
            match tail {
                PhysicalOp::Filter { input, expr, graph } => {
                    spine.push(Frame::Filter { expr, graph });
                    tail = input;
                }
                PhysicalOp::Extend {
                    input,
                    var,
                    expr,
                    graph,
                } => {
                    spine.push(Frame::Extend { var, expr, graph });
                    tail = input;
                }
                PhysicalOp::Join {
                    left,
                    right,
                    algorithm,
                } => {
                    spine.push(Frame::JoinRight {
                        right: (**right).clone(),
                        algorithm: algorithm.clone(),
                    });
                    tail = left;
                }
                PhysicalOp::Union(l, r) => {
                    spine.push(Frame::UnionRight((**r).clone()));
                    tail = l;
                }
                PhysicalOp::Minus { left, right, graph } => {
                    spine.push(Frame::MinusRight {
                        right: (**right).clone(),
                        graph,
                    });
                    tail = left;
                }
                PhysicalOp::LeftJoin {
                    left,
                    right,
                    expr,
                    graph,
                } => {
                    spine.push(Frame::LeftJoinRight {
                        right: (**right).clone(),
                        expr: expr.clone(),
                        graph,
                    });
                    tail = left;
                }
                PhysicalOp::SemiJoin {
                    left,
                    right,
                    keys,
                    graph,
                } => {
                    spine.push(Frame::SemiJoinRight {
                        right: (**right).clone(),
                        keys,
                        graph,
                        anti: false,
                    });
                    tail = left;
                }
                PhysicalOp::AntiJoin {
                    left,
                    right,
                    keys,
                    graph,
                } => {
                    spine.push(Frame::SemiJoinRight {
                        right: (**right).clone(),
                        keys,
                        graph,
                        anti: true,
                    });
                    tail = left;
                }
                _ => break,
            }
        }
        // 脊柱底叶臂（非脊柱节点）：递归克隆有界（组嵌套/子查询封顶）
        let mut acc = match tail {
            PhysicalOp::IndexScan { pattern, graph } => PhysicalOp::IndexScan {
                pattern: pattern.clone(),
                graph: graph.clone(),
            },
            PhysicalOp::IndexRangeScan {
                pattern,
                graph,
                target_var,
                constraints,
                residual,
                filter_graph,
            } => PhysicalOp::IndexRangeScan {
                pattern: pattern.clone(),
                graph: graph.clone(),
                target_var: target_var.clone(),
                constraints: constraints.clone(),
                residual: residual.clone(),
                filter_graph: filter_graph.clone(),
            },
            PhysicalOp::KnnScan {
                node_var,
                query_vec,
                k,
                graph,
                field,
            } => PhysicalOp::KnnScan {
                node_var: node_var.clone(),
                query_vec: query_vec.clone(),
                k: *k,
                graph: graph.clone(),
                field: field.clone(),
            },
            PhysicalOp::KnnAnnScan {
                node_var,
                query_vec,
                k,
                ef,
                graph,
                field,
            } => PhysicalOp::KnnAnnScan {
                node_var: node_var.clone(),
                query_vec: query_vec.clone(),
                k: *k,
                ef: *ef,
                graph: graph.clone(),
                field: field.clone(),
            },
            // 批 AO：纯数据算子逐字段克隆（无缓存槽——查询期物化，同 KnnScan 口径）
            PhysicalOp::PprScan {
                node_var,
                seeds,
                seed_var,
                damping,
                preds,
                graph,
            } => PhysicalOp::PprScan {
                node_var: node_var.clone(),
                seeds: seeds.clone(),
                seed_var: seed_var.clone(),
                damping: *damping,
                preds: preds.clone(),
                graph: graph.clone(),
            },
            PhysicalOp::PprPipe {
                input,
                node_var,
                seed_var,
                damping,
                preds,
                graph,
            } => PhysicalOp::PprPipe {
                input: Box::new((**input).clone()),
                node_var: node_var.clone(),
                seed_var: seed_var.clone(),
                damping: *damping,
                preds: preds.clone(),
                graph: graph.clone(),
            },
            // 批 AQ：纯数据算子逐字段克隆（模型标识字符串 + 图上下文——
            // 句柄经 ExecCtx 注入解析，不驻算子，同 KnnScan 口径）
            PhysicalOp::ScoreScan {
                node_var,
                model,
                graph,
            } => PhysicalOp::ScoreScan {
                node_var: node_var.clone(),
                model: model.clone(),
                graph: graph.clone(),
            },
            // 批 BS：纯数据算子逐字段克隆（同 KnnScan 口径）
            PhysicalOp::BestCandidateScan {
                node_var,
                subject,
                predicate,
                graph,
            } => PhysicalOp::BestCandidateScan {
                node_var: node_var.clone(),
                subject: subject.clone(),
                predicate: predicate.clone(),
                graph: graph.clone(),
            },
            // 批 AZ：非叶候选流算子——尾臂递归克隆（ScorePipe 直接嵌套每 Join
            // 层至多一个、parser 组嵌套封顶有界，不进六脊柱）
            PhysicalOp::ScorePipe {
                input,
                node_var,
                model,
                graph,
            } => PhysicalOp::ScorePipe {
                input: Box::new((**input).clone()),
                node_var: node_var.clone(),
                model: model.clone(),
                graph: graph.clone(),
            },
            PhysicalOp::Values { vars, rows } => PhysicalOp::Values {
                vars: vars.clone(),
                rows: rows.clone(),
            },
            PhysicalOp::Group {
                input,
                group_vars,
                aggregations,
            } => PhysicalOp::Group {
                input: Box::new((**input).clone()),
                group_vars: group_vars.clone(),
                aggregations: aggregations.clone(),
            },
            PhysicalOp::Project { input, projection } => PhysicalOp::Project {
                input: Box::new((**input).clone()),
                projection: projection.clone(),
            },
            PhysicalOp::Distinct(inner) => PhysicalOp::Distinct(Box::new((**inner).clone())),
            PhysicalOp::Reduced(inner) => PhysicalOp::Reduced(Box::new((**inner).clone())),
            PhysicalOp::OrderBy { input, conditions } => PhysicalOp::OrderBy {
                input: Box::new((**input).clone()),
                conditions: conditions.clone(),
            },
            PhysicalOp::Slice {
                input,
                start,
                length,
            } => PhysicalOp::Slice {
                input: Box::new((**input).clone()),
                start: *start,
                length: *length,
            },
            PhysicalOp::Service {
                silent,
                endpoint,
                inner,
            } => PhysicalOp::Service {
                silent: *silent,
                endpoint: endpoint.clone(),
                inner: Box::new((**inner).clone()),
            },
            PhysicalOp::PathScan {
                subject,
                path,
                object,
                graph,
            } => PhysicalOp::PathScan {
                subject: subject.clone(),
                path: path.clone(),
                object: object.clone(),
                graph: graph.clone(),
            },
            PhysicalOp::BackfillGraphVar { input, var, hidden } => PhysicalOp::BackfillGraphVar {
                input: Box::new((**input).clone()),
                var: var.clone(),
                hidden: hidden.clone(),
            },
            // 批 CE-A1：Leapfrog 真叶——逐字段复制（无子树）
            PhysicalOp::Leapfrog {
                atoms,
                var_order,
                graph,
            } => PhysicalOp::Leapfrog {
                atoms: atoms.clone(),
                var_order: var_order.clone(),
                graph: graph.clone(),
            },
            PhysicalOp::GraphNames { graph } => PhysicalOp::GraphNames {
                graph: graph.clone(),
            },
            PhysicalOp::ForEachGraph { graph, inner } => PhysicalOp::ForEachGraph {
                graph: graph.clone(),
                inner: Box::new((**inner).clone()),
            },
            PhysicalOp::Empty => PhysicalOp::Empty,
            // 脊柱六形态不可达（while-let 已沿左脊柱展开）。深审 O-3：原
            // `tail.clone()` 防御臂若可达将无限递归克隆——改 unreachable!
            // 显式化不变式（防御臂语义由「静默错克隆」升级为「违例即 panic」）
            PhysicalOp::Filter { .. }
            | PhysicalOp::Extend { .. }
            | PhysicalOp::Join { .. }
            | PhysicalOp::Union(..)
            | PhysicalOp::Minus { .. }
            | PhysicalOp::LeftJoin { .. }
            | PhysicalOp::SemiJoin { .. }
            | PhysicalOp::AntiJoin { .. } => {
                unreachable!(
                    "spine variants exhausted by iterative descent (batch K T4 review O-3)"
                )
            }
        };
        // 自底向上重建：rev = 最内层先包裹（与递归展开序同构）
        for f in spine.into_iter().rev() {
            acc = match f {
                Frame::Filter { expr, graph } => PhysicalOp::Filter {
                    input: Box::new(acc),
                    expr: expr.clone(),
                    graph: graph.clone(),
                },
                Frame::Extend { var, expr, graph } => PhysicalOp::Extend {
                    input: Box::new(acc),
                    var: var.clone(),
                    expr: expr.clone(),
                    graph: graph.clone(),
                },
                Frame::JoinRight { right, algorithm } => PhysicalOp::Join {
                    left: Box::new(acc),
                    right: Box::new(right),
                    algorithm,
                },
                Frame::UnionRight(r) => PhysicalOp::Union(Box::new(acc), Box::new(r)),
                Frame::MinusRight { right, graph } => PhysicalOp::Minus {
                    left: Box::new(acc),
                    right: Box::new(right),
                    graph: graph.clone(),
                },
                Frame::LeftJoinRight { right, expr, graph } => PhysicalOp::LeftJoin {
                    left: Box::new(acc),
                    right: Box::new(right),
                    expr,
                    graph: graph.clone(),
                },
                Frame::SemiJoinRight {
                    right,
                    keys,
                    graph,
                    anti,
                } => {
                    if anti {
                        PhysicalOp::AntiJoin {
                            left: Box::new(acc),
                            right: Box::new(right),
                            keys: keys.to_vec(),
                            graph: graph.clone(),
                        }
                    } else {
                        PhysicalOp::SemiJoin {
                            left: Box::new(acc),
                            right: Box::new(right),
                            keys: keys.to_vec(),
                            graph: graph.clone(),
                        }
                    }
                }
            };
        }
        acc
    }
}

/// 执行上下文：默认图读视图 + 命名图枚举 + SERVICE mock（ADR-D9），
/// 以及 unionDefaultGraph 开关（批 I T2，ADR-I1：仅影响 GraphName::Default
/// 分派的扫描范围，GRAPH 子句与写语义不变）。
/// 批 J T1 评审修复（B-M-2）：`now_lexical` 在 ExecCtx 构造期求一次——
/// SPARQL §17.4.5.1 要求同一查询执行内所有 NOW() 调用返回同值；
/// ExecCtx 每查询构造一次（exec/mod.rs execute_algebra_full 唯一生产构造点），
/// 天然满足「每查询同值、跨查询新值」。
/// 批 J T3（ADR-J5）：`from_default`/`from_named` 为查询级 FROM/FROM NAMED 显式
/// 数据集 override——非空即查询携带数据集子句，默认图读视图重定向、命名图枚举
/// 受限、unionDefaultGraph 不叠加（查询级数据选择覆盖数据集级开关）。
pub struct ExecCtx<'a, G: Graph> {
    pub graph: &'a G,
    pub named_graphs: &'a [NamedNode],
    /// 批 CE-A1（ADR-CE2，P3 #4 移门回拉）：SERVICE 远端执行器注入——
    /// None = 未注入（SERVICE 非 SILENT fail-closed Err / SILENT 单位空解）；
    /// Some 时 inner 序列化文本经其真实求值（零网络红线：HTTP 实现归装配层）
    pub service_executor: Option<&'a dyn service::ServiceExecutor>,
    /// unionDefaultGraph：true = 无 GRAPH 的 BGP/路径扫描在
    /// 「默认图 ∪ 全部命名图」上匹配（同 (s,p,o) 去重）；false = 标准默认图语义
    pub union_default: bool,
    /// NOW() 查询级缓存：构造期求值的 xsd:dateTime 词法（同一查询执行内恒同值）
    pub now_lexical: String,
    /// 活动图（批 J T2）：EXISTS/NotExists 内嵌模式求值所在图。Filter/LeftJoin/
    /// Extend 三个携带表达式求值的算子经 plan_with_graph 把图上下文写进算子字段，
    /// 执行期以 `with_active_graph` 派生影子 ctx 传入 eval（活动图传播——GRAPH <g>
    /// 内 EXISTS 须在 g 上求值，W3C exists03 锚）；顶层构造恒为 Default。
    pub active_graph: GraphName,
    /// `GRAPH <g> { Subquery/Values }` 原生逐图作用域（Some 时 default_view 仅读该单图）
    pub active_default_graph: Option<NamedNode>,
    /// FROM <g> 默认图集（批 J T3）：非空时默认图读视图 = 该图集并集（多 FROM
    /// 合并去重），union 开关不叠加（ADR-J5）；空 = 无 FROM 子句
    pub from_default: Vec<NamedNode>,
    /// FROM NAMED <g> 命名图集（批 J T3）：非空时 GRAPH 子句只可达该图集、
    /// GRAPH ?g 只枚举该图集；空 = 无 FROM NAMED 子句
    pub from_named: Vec<NamedNode>,
    /// 批 BJ（ADR-BJ4，工单 R3）：本查询累计物化行数（引用共享——影子 ctx 与
    /// 外层共用同一计数器，同 exists_evals 口径；单查询总配额维度）。
    /// 消费点 = ExecCtx::row_checkpoint（扫描/join/过滤/聚合行产循环每行一次，
    /// 每 1024 行做 guard 硬检：墙钟/取消/行配额三检——线程局部 QueryGuard
    /// 由装配层设置；无护栏线程硬检退化为既有 exec_deadline 检查）。
    pub rows_seen: &'a std::cell::Cell<u64>,
    /// EXISTS 求值计数（批 K T2，Debt #57 护栏路线，ADR-K3）：exists_match 每次
    /// 调用 +1，超 `max_exists_evals` → ExprError::ResourceLimit 静态传播（查询级
    /// 拒查，HTTP 400 语义）。**引用共享**：with_active_graph 影子 ctx 派生复制
    /// 引用、与外层共用同一计数器（单次查询总预算口径，防影子分裂漏管）；
    /// AtomicUsize（Relaxed）零 Sync 负担（每调用一次 fetch_add ≈ 数 ns，对 µs
    /// 级 EXISTS 调用可忽略）。
    pub exists_evals: &'a std::sync::atomic::AtomicUsize,
    /// 单次查询 EXISTS 求值次数预算（默认 MAX_EXISTS_EVALS；测试注入小预算
    /// 锁边界——spq_k_exists_profile 超限/限内双锚）
    pub max_exists_evals: usize,
    /// 执行级墙钟 deadline（批 L T3，Debt #59②，ADR-L2）：装配入口（exec/mod.rs
    /// execute_algebra_full，含 optimize/plan/precheck 阶段——T3 双审 A-M-1 口径
    /// 修正，「execute 入口」旧述失真）= `Instant::now() + MAX_EXEC_WALLCLOCK`；
    /// 检查点 = exists_match 入口 +
    /// transitive_closure 每轮 frontier（v1 仅两处，评审 M-2 诚实口径）；
    /// 超限 → ExprError::ResourceLimit 静态传播（400 语义，同 #57 通道）。
    /// 影子 ctx 原样透传（WallInstant: Copy）。
    pub exec_deadline: WallInstant,
    /// union 视图查询级缓存（批 Q2 T6，ADR-Q2-6，Debt #63 清偿）：union_default
    /// 开态（且无显式数据集）首次**视图画访问**时一次性物化「默认图 ∪ 全部命名图」，
    /// 跨算子/影子 ctx 共享（Rc 同实例——with_active_graph 派生克隆 Rc）。
    /// RefCell 借用不出同步函数体（执行器单线程无 await 点，实证钉档）。
    /// 批 Q2 T7 对抗复审修订（路由双轨）：BGP 单发 s 绑定扫描不触发物化（逐图
    /// 点查路由，`default_view_quads`）；视图通路承接 s 自由扫描 + 路径求值
    /// 逐跳访问（`default_view_quads_path`——bench Q2 复跑 mem 汇总 0.37→1.18
    /// 回归根因 = 单发点查被迫全建视图，双轨后回落）
    pub union_view: std::rc::Rc<std::cell::RefCell<Option<UnionView>>>,
    /// 查询级 knn_ann 惰性索引缓存（挂载在每查询新建的 ExecCtx 上，确保 PhysicalOp
    /// 保持 Send + Sync 且跨请求计划复用不残留陈旧 HNSW 视图）
    pub knn_ann_cache: KnnAnnCache,
    /// 自定义函数解析钩（批 R T6-A3，ADR-R10）：宿主（SHACL 桥）注入的
    /// ListParameterExpressionFunction 解析器；None = 未知函数恒 UnknownFunction
    /// （批 J B-M-2 现状）。影子 ctx 引用透传。
    pub custom_fn: Option<&'a (dyn CustomFnResolver + Send + Sync)>,
    /// HNSW 索引注入解析钩（批 AK，ADR-AK3）：rena:knn_ann 算子执行期先经此
    /// 解析跨查询共享索引（(图, 维度) → 索引）；None = 无注入（算子内建惰性
    /// 路径，批 AH 既有行为）。**正确性门控在算子侧**：显式数据集（FROM）/
    /// union 视图下的默认图不注入（共享索引内容 ≠ 查询视图）；命名图恒可
    /// 注入（图内容与视图无关）。影子 ctx 引用透传。
    pub embedding_index: Option<&'a HnswIndexProvider>,
    /// 批 AQ（ADR-AQ3）：rena:score 神经打分解析钩——"name@version" →
    /// ScoreHandle；None = 无注入（ScoreScan 算子 ScorerNotFound **报错不
    /// 静默**，深查 §6.1）。影子 ctx 引用透传。
    pub score_registry: Option<&'a ScoreResolver>,
    /// 批 BB（ADR-BB3）：scorer 调用统计收集槽引用（None = 零开销现状）；
    /// 影子 ctx 引用透传（同 score_registry 口径）
    pub score_stats: Option<&'a ScoreExecStats>,
}

/// union 视图（批 Q2 T6 / ADR-Q2-6，Debt #63）：「默认图 ∪ 全部命名图」的
/// 一次性物化快照（ExecCtx 查询级生命周期内存储为只读快照，一致性由
/// MVCC/快照读契约承担——同 default_view_quads 旧逐调用物化口径）。
/// `all` = 同 (s,p,o) 去重后全量（首见序：默认图段先行、命名图按 named_graphs
/// 枚举序——与旧逐调用物化逐字同序）；`by_s` = 主语 → (p,o) 列表（path 锚定
/// 点查 O(deg)，BFS 逐跳 G 因子消解）。g 分量不入视图（chokepoint 全消费点
/// ——execute_scan Default 臂 / path quads_of / graph_nodes——均不读 g，钉档）
pub struct UnionView {
    all: Vec<(Term, NamedNode, Term)>,
    by_s: HashMap<Term, Vec<(NamedNode, Term)>>,
}

impl UnionView {
    /// 构建：默认图段 + 逐命名图段，同 (s,p,o) 见前去重（首见序保持）
    pub(crate) fn build<G: Graph>(graph: &G, named_graphs: &[NamedNode]) -> UnionView {
        let mut seen: HashSet<(Term, NamedNode, Term)> = HashSet::new();
        let mut all: Vec<(Term, NamedNode, Term)> = Vec::new();
        let mut ingest = |q: Quad| {
            let key = (q.s.clone(), q.p.clone(), q.o.clone());
            if seen.insert(key) {
                all.push((q.s, q.p, q.o));
            }
        };
        for q in graph.quads(None, None, None) {
            ingest(q);
        }
        for gn in named_graphs {
            for q in graph.quads_in_graph(gn, None, None, None) {
                ingest(q);
            }
        }
        let mut by_s: HashMap<Term, Vec<(NamedNode, Term)>> = HashMap::new();
        for (s, p, o) in &all {
            by_s.entry(s.clone())
                .or_default()
                .push((p.clone(), o.clone()));
        }
        UnionView { all, by_s }
    }
}

/// EXISTS 求值次数预算默认值（批 K T2，ADR-K3 定标）：剖析实测合法负载峰值
/// = 结果行数 × 每行 EXISTS 数（20k 行 × 1 EXISTS = 20k 调用，exists_probe
/// release 实测）→ ×10 余量写死 200_000；W3C 套件 EXISTS 调用峰值 ≪ 此值
/// （套件行数十级），合法查询零压迫——护栏防的是病态放大（中间行爆炸 ×
/// 每行 EXISTS 全扫，exec 段 O(行×数据集) 无索引点查，#57 残余性能面留债）。
pub const MAX_EXISTS_EVALS: usize = 200_000;

/// 执行级墙钟预算默认值（批 L T3，ADR-L2 定标）：T1 剖析合法负载 EXISTS
/// 20k 行 = 5.77s（release，索引面前基线）→ ×10 ≈ 57.7s → **60s**（≥30s
/// 产品级慢查询下限满足）。检查点 v1 仅两处（exists_match 入口 +
/// transitive_closure 每轮）；无 EXISTS/闭包的重形态不受约束；单次算子
/// 调用内不可中断。v1 常量不可配（多租户配额体系 v2 归口）。
pub const MAX_EXEC_WALLCLOCK: std::time::Duration = std::time::Duration::from_secs(60);

/// 墙钟时刻垫片（批 AG / ADR-AG2）：原生 = `std::time::Instant` **逐字别名**
/// （类型/语义/比较/加法零变化）；wasm32-unknown-unknown 无 OS 时钟
/// （`Instant::now` 运行时 panic——Node 冒烟实证）→ 零流逝假钟：`now()`
/// 恒等值、`+ 时长` 不前进 ⇒ 检查点 `now() > deadline` 恒 false，**执行级
/// 墙钟在 wasm 不设防**（台账 batchAG §3 登记——嵌入式/客户端形态无多租户
/// 资源防护诉求，真墙钟归 wasip1/宿主侧）。
#[cfg(not(target_arch = "wasm32"))]
pub type WallInstant = std::time::Instant;
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WallInstant;
#[cfg(target_arch = "wasm32")]
impl WallInstant {
    pub fn now() -> Self {
        Self
    }

    /// 批 BB（ADR-BB3）：scorer 批计时垫片——零流逝假钟 elapsed 恒 0
    ///（退化口径同墙钟；原生 = Instant::elapsed 逐字）
    pub fn elapsed(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}
#[cfg(target_arch = "wasm32")]
impl std::ops::Add<std::time::Duration> for WallInstant {
    type Output = Self;
    fn add(self, _rhs: std::time::Duration) -> Self {
        Self
    }
}

impl<'a, G: Graph> ExecCtx<'a, G> {
    /// 批 BJ（ADR-BJ4，工单 R3）：行产检查点——扫描/join/过滤/聚合的行产
    /// 循环每行调用；行配额每行检查，墙钟/取消与exec_deadline每1024行检查。
    /// 小于1024的中间行预算也不能越限，超限 → ResourceLimit 终止查询
    ///（含 count-all 纯扫型——工单 R3① 的核心诉求：旧墙钟仅 EXISTS/闭包
    /// 两检查点，无 EXISTS 的重形态不可中断、可磨 10 分钟）。
    pub fn row_checkpoint(&self) -> Result<(), ExprError> {
        let n = self.rows_seen.get().saturating_add(1);
        self.rows_seen.set(n);
        crate::exec::guard::check_records(n)?;
        if n & 1023 == 0 {
            let mut cancelled = false;
            crate::exec::guard::check(&mut cancelled)?;
            if !cancelled && WallInstant::now() > self.exec_deadline {
                return Err(ExprError::ResourceLimit(format!(
                    "查询超墙钟上限，服务端终止（MAX_EXEC_WALLCLOCK={:?}）",
                    MAX_EXEC_WALLCLOCK
                )));
            }
        }
        Ok(())
    }

    /// 轻量工作计数检查点（非物化行内循环用：不计入 `max_records` 物化行配额，
    /// 每 1024 步检查一次 `QueryGuard` 取消/超时与 `exec_deadline`）。
    #[inline]
    pub fn tick_checkpoint(&self) -> Result<(), ExprError> {
        std::thread_local! {
            static EXEC_WORK_TICK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        let n = EXEC_WORK_TICK.with(|c| {
            let next = c.get().wrapping_add(1);
            c.set(next);
            next
        });
        if n & 1023 == 0 {
            let mut cancelled = false;
            crate::exec::guard::check(&mut cancelled)?;
            if !cancelled && WallInstant::now() > self.exec_deadline {
                return Err(ExprError::ResourceLimit(format!(
                    "查询超墙钟上限，服务端终止（MAX_EXEC_WALLCLOCK={:?}）",
                    MAX_EXEC_WALLCLOCK
                )));
            }
        }
        Ok(())
    }

    /// `#148`（H5）：检查底层图扫描是否记录了冷读介质损坏错误；正常路径零锁零开销
    #[inline]
    pub fn check_graph_error(&self) -> Result<(), ExprError> {
        if let Some(err) = self.graph.take_scan_error() {
            return Err(ExprError::Storage(err.to_string()));
        }
        Ok(())
    }

    /// 派生活动图影子上下文（批 J T2）：仅替换 active_graph，其余字段原样透传。
    /// 活动图只影响 eval_expr 的 EXISTS 落点，扫描算子的图上下文由算子字段
    /// （plan_with_graph 下推）决定，故影子 ctx 可安全贯穿输入算子执行。
    /// 批 K T2：exists_evals 引用原样透传——影子与外层共用同一计数器（单次
    /// 查询总预算口径）。批 L T3：exec_deadline 同口径原样透传（Instant: Copy）。
    pub fn with_active_graph(&'a self, g: &GraphName) -> ExecCtx<'a, G> {
        ExecCtx {
            graph: self.graph,
            named_graphs: self.named_graphs,
            service_executor: self.service_executor,
            union_default: self.union_default,
            now_lexical: self.now_lexical.clone(),
            active_graph: g.clone(),
            active_default_graph: self.active_default_graph.clone(),
            from_default: self.from_default.clone(),
            from_named: self.from_named.clone(),
            exists_evals: self.exists_evals,
            max_exists_evals: self.max_exists_evals,
            exec_deadline: self.exec_deadline,
            rows_seen: self.rows_seen,
            // 批 Q2 T6：Rc 克隆共享同一 union 视图缓存（影子分裂不重建，
            // 同 exists_evals 引用共享口径）
            union_view: self.union_view.clone(),
            knn_ann_cache: self.knn_ann_cache.clone(),
            custom_fn: self.custom_fn,
            // 批 AK（ADR-AK3）：HNSW 注入解析钩原样透传（引用共享）
            embedding_index: self.embedding_index,
            // 批 AQ（ADR-AQ3）：score 解析钩原样透传（引用共享）
            score_registry: self.score_registry,
            // 批 BB（ADR-BB3）：统计收集槽引用透传（同口径共享）
            score_stats: self.score_stats,
        }
    }

    pub fn with_graph_scope(&'a self, gn: &NamedNode) -> ExecCtx<'a, G> {
        let mut sub = self.with_active_graph(&GraphName::Named(gn.clone()));
        sub.active_default_graph = Some(gn.clone());
        sub
    }

    /// 查询级显式数据集是否存在（FROM/FROM NAMED 任一非空，批 J T3 ADR-J5）。
    /// 存在时数据集完全由子句定义：默认图读视图重定向、命名图集受限、
    /// union 开关不叠加。
    pub fn has_dataset(&self) -> bool {
        !self.from_default.is_empty() || !self.from_named.is_empty()
    }

    /// 命名图成员判定（批 J T3）：显式数据集下仅 FROM NAMED 集合成员可被 GRAPH
    /// 子句访问（SPARQL 1.1 §13.2 数据集构成：GRAPH <iri> 对数据集外图求值恒空）；
    /// 无显式数据集 → 存储全部命名图可达（既有语义）。
    pub fn graph_in_dataset(&self, gn: &NamedNode) -> bool {
        !self.has_dataset() || self.from_named.contains(gn)
    }

    /// 将 `GraphName` 归约为单个具体图（多图并集/变量图返回 Complex）。
    pub(crate) fn concrete_target_graph<'b>(&'b self, graph: &'b GraphName) -> ConcreteGraph<'b> {
        match graph {
            GraphName::Default => {
                if let Some(gn) = &self.active_default_graph {
                    ConcreteGraph::Single(Some(gn))
                } else if self.has_dataset() {
                    if self.from_default.is_empty() {
                        ConcreteGraph::Empty
                    } else if self.from_default.len() == 1 {
                        ConcreteGraph::Single(Some(&self.from_default[0]))
                    } else {
                        ConcreteGraph::Complex
                    }
                } else if self.union_default {
                    ConcreteGraph::Complex
                } else {
                    ConcreteGraph::Single(None)
                }
            }
            GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
                if self.graph_in_dataset(gn) {
                    ConcreteGraph::Single(Some(gn))
                } else {
                    ConcreteGraph::Empty
                }
            }
            GraphName::Variable(_) | GraphName::Enumerate { .. } => ConcreteGraph::Complex,
        }
    }

    /// 命名图枚举（GRAPH ?g 用，批 J T3）：显式数据集下 = FROM NAMED 集合
    /// （FROM 单独存在而无 FROM NAMED 时为空集）；否则 = 存储全部命名图。
    pub fn dataset_named_graphs(&self) -> Vec<&NamedNode> {
        if self.has_dataset() {
            self.from_named.iter().collect()
        } else {
            self.named_graphs.iter().collect()
        }
    }

    /// 默认图读视图取数 chokepoint（批 J T3 统一 execute_scan 与 path.rs quads_of）：
    /// ① FROM override（from_default 非空）：FROM 图集并集（同 (s,p,o) 去重）——
    ///    ADR-J5，union 开关不叠加（查询级数据选择覆盖数据集级开关）；
    /// ② FROM NAMED 单独存在（from_default 空但有显式数据集）：默认图为空图
    ///    （SPARQL §13.2：数据集完全由子句定义，无 FROM 即无默认图内容）；
    /// ③ 无显式数据集：union_default 开 → 默认图 ∪ 全部命名图（去重）；
    ///    关 → 仅默认图（标准语义）。
    /// union 分支性能路由（批 Q2 T7 对抗复审二次修订，ADR-Q2-6 修订注记——
    /// bench Q2 复跑实证：mem 汇总 0.37→1.18 / disk 0.54→3.51 回归根因 =
    /// 高选择性形态（s/p/o 任一绑定）被迫全视图物化 O(view)，旧逐图**过滤下推**
    /// 扫描只触匹配 quad〔iron-city q15 p 绑定形态 L 2.36ms vs 视图初版 10.9ms〕）：
    /// **任一绑定 → 逐图过滤点查**（批 L 实证形态，不触物化）；**全自由 → 缓存
    /// 视图**（多模式全自由摊薄；单模式全自由与逐图同构——同是全量+去重一遍）。
    /// 路径求值（BFS 逐跳 s 绑定）经 `default_view_quads_path` 恒走视图——
    /// Debt #63 G 因子面（V×G 逐跳放大）由视图 by_s 点查消解，不回摆。
    /// 两路由结果集逐字全等（同一去重首见序规则，仅取数路径不同）。
    pub fn default_view_quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Vec<Quad> {
        let mut out = Vec::new();
        self.collect_default_view(&mut out, s, p, o, None);
        out
    }

    /// 批 BK（ADR-BK2）：带上限的默认图视图收集——cap 生效于**底层惰性迭代**
    /// （早停即停 decode：DiskGraph 扫描迭代器为批 BJ 惰性 decode，此处提前
    /// break 后剩余行零成本）。旧形态 cap 只在 execute_scan 的行循环上生效，
    /// 谓语桶 Vec<Quad> 全量先物化——FROM 查询的 LIMIT 早停名存实亡（实测
    /// 纯扫描+LIMIT 100 176ms vs 全量 308ms——decode 全额支付）。union 视图
    /// 分支保持全量物化后截断（视图本为查询级一次性物化语义，非本批路径）。
    pub fn default_view_quads_capped(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        cap: Option<usize>,
    ) -> Vec<Quad> {
        let mut out = Vec::new();
        self.collect_default_view(&mut out, s, p, o, cap);
        out
    }

    /// 默认图视图收集本体（cap = Some 时收集到 cap 行即停——FROM 去重分支
    /// 跨图 seen 集语义不变，提前停不影响「首见序」正确性：前 cap 行与
    /// 全量前 cap 行逐字一致）
    fn collect_default_view(
        &self,
        out: &mut Vec<Quad>,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        cap: Option<usize>,
    ) {
        if let Some(gn) = &self.active_default_graph {
            for q in self.graph.quads_in_graph(gn, s, p, o) {
                out.push(q);
                if cap.is_some_and(|c| out.len() >= c) {
                    break;
                }
            }
            return;
        }
        if self.has_dataset() {
            if self.from_default.len() == 1 {
                for q in self.graph.quads_in_graph(&self.from_default[0], s, p, o) {
                    out.push(q);
                    if cap.is_some_and(|c| out.len() >= c) {
                        break;
                    }
                }
                return;
            }
            let mut seen: HashSet<(Term, NamedNode, Term)> = HashSet::new();
            'from: for gn in &self.from_default {
                for q in self.graph.quads_in_graph(gn, s, p, o) {
                    if seen.insert((q.s.clone(), q.p.clone(), q.o.clone())) {
                        out.push(q);
                        if cap.is_some_and(|c| out.len() >= c) {
                            break 'from;
                        }
                    }
                }
            }
        } else if self.union_default {
            if s.is_none() && p.is_none() && o.is_none() {
                let mut v = self.union_quads_via_view(s, p, o);
                if let Some(c) = cap {
                    v.truncate(c);
                }
                out.extend(v);
            } else {
                let mut v = self.union_quads_per_graph(s, p, o);
                if let Some(c) = cap {
                    v.truncate(c);
                }
                out.extend(v);
            }
        } else {
            for q in self.graph.quads(s, p, o) {
                out.push(q);
                if cap.is_some_and(|c| out.len() >= c) {
                    break;
                }
            }
        }
    }

    /// 路径求值专用 union 取数（批 Q2 T6/T7，Debt #63）：BFS 逐跳/Sequence 逐左行
    /// 为**同查询内高频重复访问**——恒走查询级缓存视图（首跳建视图 O(V_view)，
    /// 后续每跳 by_s 点查 O(deg)，G 因子消解）；非 union / 显式数据集分支与
    /// `default_view_quads` 同路。
    pub fn default_view_quads_path(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Vec<Quad> {
        if self.active_default_graph.is_none() && !self.has_dataset() && self.union_default {
            self.union_quads_via_view(s, p, o)
        } else {
            self.default_view_quads(s, p, o)
        }
    }

    /// union 逐图过滤点查（批 L 前逐调用物化的 s 绑定等价形——存储侧按 (s,p,o)
    /// 过滤下推，G × 点查；去重首见序：默认图段先行、命名图按枚举序，与视图
    /// 路由逐字全等）
    fn union_quads_per_graph(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Vec<Quad> {
        let mut seen: HashSet<(Term, NamedNode, Term)> = HashSet::new();
        let mut out: Vec<Quad> = Vec::new();
        // 默认图段直接登记不查重（默认图内行为与关态逐字一致）
        for q in self.graph.quads(s, p, o) {
            seen.insert((q.s.clone(), q.p.clone(), q.o.clone()));
            out.push(q);
        }
        // 命名图段查重后补入（跨图重复源只保留首次出现）
        for gn in self.named_graphs {
            for q in self.graph.quads_in_graph(gn, s, p, o) {
                if seen.insert((q.s.clone(), q.p.clone(), q.o.clone())) {
                    out.push(Quad { g: None, ..q });
                }
            }
        }
        out
    }

    /// union 缓存视图通路（批 Q2 T6，ADR-Q2-6）：首次访问一次性物化
    /// 「默认图 ∪ 全部命名图」（去重首见序与逐图点查路由逐字一致），后续调用
    /// 命中缓存；s 绑定点查走 by_s 索引 O(deg)，s 自由全量遍历 + p/o 过滤
    /// （p/o 起首选择性 = Debt #61 裁决不建索引，batchQ2-scan-matrix 台账）
    fn union_quads_via_view(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Vec<Quad> {
        if self.union_view.borrow().is_none() {
            let view = UnionView::build(self.graph, self.named_graphs);
            *self.union_view.borrow_mut() = Some(view);
        }
        let borrow = self.union_view.borrow();
        let view = borrow.as_ref().expect("union view just built");
        let p_match = |qp: &NamedNode| p.is_none_or(|p| p == qp);
        let o_match = |qo: &Term| o.is_none_or(|o| o == qo);
        match s {
            Some(s) => view
                .by_s
                .get(s)
                .into_iter()
                .flatten()
                .filter(|(qp, qo)| p_match(qp) && o_match(qo))
                .map(|(qp, qo)| Quad {
                    g: None,
                    s: s.clone(),
                    p: qp.clone(),
                    o: qo.clone(),
                })
                .collect(),
            None => view
                .all
                .iter()
                .filter(|(_, qp, qo)| p_match(qp) && o_match(qo))
                .map(|(qs, qp, qo)| Quad {
                    g: None,
                    s: qs.clone(),
                    p: qp.clone(),
                    o: qo.clone(),
                })
                .collect(),
        }
    }
}

/// 子查询图上下文决策（批 J T5 基址子项，M-4 + 评审 M-1）：投影裁剪图变量（且非
/// `SELECT *` 占位）→ `Enumerate`（逐图扫描不绑定图变量，作用域隔离——内层 ?g 为
/// 自由变量按对象位匹配，M-4 语义保持），并返回外层需回填的图变量（§18.2.2.6
/// GRAPH var 边界 μ ∪ {var:i}，评审 M-1：外层 ?g 仍须在 GRAPH 边界补绑）；
/// 否则原样穿透（`SELECT *` 隐式暴露图变量，预绑定 = §18.2.2.6 join 语义，sq02 锚）。
/// 返回值 = (内层图上下文, 外层回填目标变量名；None = 无需回填)。
fn subquery_graph(projection: &[Variable], graph: &GraphName) -> (GraphName, Option<Variable>) {
    match graph {
        GraphName::Variable(v) if !projection.iter().any(|p| p.0 == "*" || p.0 == v.0) => {
            // 图身份回填源：隐藏变量（保留 `__` 内部前缀约定，同 parser `__t9having_`）
            let hidden = Variable(format!("__g_{}", v.0));
            (
                GraphName::Enumerate {
                    backfill: Some(hidden),
                },
                Some(v.clone()),
            )
        }
        other => (other.clone(), None),
    }
}

/// 执行递归兜底（批 J 深审 C-1 第二道防线；批 K T1 重定标留档）：
/// 批 K T1 已根治链/BGP 递归面（六脊柱形态 × 十函数迭代化，ADR-K1——translate/
/// plan/optimize/precheck/substitute/parser 作用域校验全链）；批 J 的
/// MAX_CHAIN_DEPTH=64 / MAX_BGP_ELEMS=128 两道 400 护栏随之移除（递归面消失，
/// 护栏转为无面拒查，ADR-K2）。
/// 本兜底防的是**残余有界递归面**：组嵌套（parser MAX_PARSE_DEPTH=128 封顶）+
/// 子查询（≤63 层双帧计费）经 Graph/Subquery/Project 等查询级修饰节点的递归
/// 下降——合法最深查询 execute_inner 深度 ≪ 256，未来若出现护栏漏网的新递归
/// 回归，以 Err 而非栈溢出终止（两约束核对：合法最深 < 256 < debug 崩溃阈值）。
/// 批 K T1 Step 4 实测留档（depth_probe，debug 2MB 等效面）：子查询嵌套 60 层
/// （≤63 封顶附近，每层 Subquery+Project 等 2-3 帧 ≈ 深度 120-180）执行成功
/// 未触兜底；组嵌套 55 层成功；嵌套 EXISTS 25 层成功、40 层被 parser 128 在
/// 解析期拒——EXISTS 面永达不到执行兜底（exists_match 每级 execute 深度重启
/// + 嵌套 EXISTS 每层消耗 parse depth，由 parser 128 首道防线收口）。
pub const MAX_EXEC_DEPTH: usize = 256;

/// Algebra→物理计划（v1 简化：直译；优化在 plan 之前由 T5 Optimizer 管线完成，
/// 见 `exec::execute_algebra_with_service`）。
/// 批 K T1：左深脊柱迭代化（Extend/Filter/Join-left/Union-left/Minus-left/
/// LeftJoin-left 六形态，ADR-K1），链长护栏移除（Debt #56 根治）。
/// 计划期上下文（批 CE-A1，P2 #17 移门回拉）：基数估计器 + WCOJ 路由开关
/// 贯穿 plan 族——plan_bgp 的环形识别（optimize::ring）+ AGM×4 路由消费
/// 估计器（与 reorder pass 同一注入源：exec/mod.rs 装配 HeuristicEstimator
/// {stats: cfg.stats}；无注入 = 权重表退化路径，路由判定同口径成立）
struct PlanCtx<'e> {
    est: &'e dyn crate::optimize::CardinalityEstimator,
    wcoj: bool,
    default_opt_graph: &'e GraphName,
}

pub fn plan(p: &GraphPattern) -> Result<PhysicalOp, QueryError> {
    let est = crate::optimize::HeuristicEstimator { stats: None };
    plan_depth(
        p,
        &PlanCtx {
            est: &est,
            wcoj: true,
            default_opt_graph: &GraphName::Default,
        },
    )
}

/// 批 CE-A1（P2 #17）：估计器注入计划入口——exec/mod.rs 执行/explain 装配点
/// 经此把 cfg.stats 同源估计器穿进 plan_bgp 路由判定（?explain 计划树与
/// 实际执行计划同源）；est=None = 权重表退化；wcoj=false = 禁用环形路由
///（ExecConfig.disable_wcoj 对拍/回归锚通道）
pub fn plan_with_estimator(
    p: &GraphPattern,
    est: Option<&dyn crate::optimize::CardinalityEstimator>,
    wcoj: bool,
) -> Result<PhysicalOp, QueryError> {
    plan_with_estimator_in(p, est, wcoj, &GraphName::Default)
}

/// 指定默认图统计上下文的计划入口（单 `FROM <G>` 时将 `GraphName::DefaultSource(G)` 传入 `should_route`）
pub fn plan_with_estimator_in(
    p: &GraphPattern,
    est: Option<&dyn crate::optimize::CardinalityEstimator>,
    wcoj: bool,
    default_opt_graph: &GraphName,
) -> Result<PhysicalOp, QueryError> {
    let fallback = crate::optimize::HeuristicEstimator { stats: None };
    let est: &dyn crate::optimize::CardinalityEstimator = est.unwrap_or(&fallback);
    plan_depth(
        p,
        &PlanCtx {
            est,
            wcoj,
            default_opt_graph,
        },
    )
}

/// 计划递归（六脊柱迭代化）：while-let 沿 inner/left 下行收帧，脊柱底经
/// `plan_leaf` 处理（Bgp/Path/Graph/Values/Subquery/Group/Project/... 臂，
/// 递归有界），`.rev()` 自底向上应用帧——构造节点与递归版逐字同构
fn plan_depth(p: &GraphPattern, pc: &PlanCtx) -> Result<PhysicalOp, QueryError> {
    enum Frame<'a> {
        Extend {
            var: &'a Variable,
            expr: &'a Expr,
        },
        Filter {
            expr: &'a Expr,
        },
        JoinRight(&'a GraphPattern),
        UnionRight(&'a GraphPattern),
        MinusRight(&'a GraphPattern),
        LeftJoinRight {
            right: &'a GraphPattern,
            expr: &'a Option<Expr>,
        },
        SemiJoinRight {
            right: &'a GraphPattern,
            anti: bool,
        },
    }
    let mut spine: Vec<Frame> = Vec::new();
    let mut tail = p;
    loop {
        match tail {
            GraphPattern::Extend { inner, var, expr } => {
                spine.push(Frame::Extend { var, expr });
                tail = inner;
            }
            GraphPattern::Filter { expr, inner } => {
                spine.push(Frame::Filter { expr });
                tail = inner;
            }
            GraphPattern::Join(l, r) => {
                spine.push(Frame::JoinRight(r));
                tail = l;
            }
            GraphPattern::Union(l, r) => {
                spine.push(Frame::UnionRight(r));
                tail = l;
            }
            GraphPattern::Minus(l, r) => {
                spine.push(Frame::MinusRight(r));
                tail = l;
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                spine.push(Frame::LeftJoinRight { right, expr });
                tail = left;
            }
            GraphPattern::SemiJoin { left, right } => {
                spine.push(Frame::SemiJoinRight { right, anti: false });
                tail = left;
            }
            GraphPattern::AntiJoin { left, right } => {
                spine.push(Frame::SemiJoinRight { right, anti: true });
                tail = left;
            }
            _ => break,
        }
    }
    let mut acc = plan_leaf(tail, pc)?;
    for f in spine.into_iter().rev() {
        acc = match f {
            Frame::Extend { var, expr } => PhysicalOp::Extend {
                input: Box::new(acc),
                var: var.clone(),
                expr: expr.clone(),
                graph: GraphName::Default,
            },
            Frame::Filter { expr } => PhysicalOp::Filter {
                input: Box::new(acc),
                expr: expr.clone(),
                graph: GraphName::Default,
            },
            Frame::JoinRight(r) => plan_join(acc, r, &GraphName::Default, true, pc)?,
            Frame::UnionRight(r) => PhysicalOp::Union(Box::new(acc), Box::new(plan_depth(r, pc)?)),
            Frame::MinusRight(r) => PhysicalOp::Minus {
                left: Box::new(acc),
                right: Box::new(plan_depth(r, pc)?),
                graph: GraphName::Default,
            },
            Frame::LeftJoinRight { right, expr } => PhysicalOp::LeftJoin {
                left: Box::new(acc),
                right: Box::new(plan_depth(right, pc)?),
                expr: expr.clone(),
                graph: GraphName::Default,
            },
            Frame::SemiJoinRight { right, anti } => {
                plan_semi_join(acc, right, &GraphName::Default, true, anti, pc)?
            }
        };
    }
    Ok(acc)
}

/// 脊柱底（非脊柱节点）计划：原 plan 其余臂（递归有界——组嵌套/子查询 parser 封顶）
fn plan_leaf(p: &GraphPattern, pc: &PlanCtx) -> Result<PhysicalOp, QueryError> {
    Ok(match p {
        GraphPattern::Bgp(pats) => plan_bgp(pats, &GraphName::Default, pc)?,
        GraphPattern::Path {
            subject,
            path,
            object,
        } => PhysicalOp::PathScan {
            subject: subject.clone(),
            path: path.clone(),
            object: object.clone(),
            graph: GraphName::Default,
        },
        GraphPattern::Graph { graph, inner } => plan_with_graph_depth(inner, graph, pc)?,
        GraphPattern::Values { vars, rows } => PhysicalOp::Values {
            vars: vars.clone(),
            rows: rows.clone(),
        },
        GraphPattern::Subquery {
            algebra,
            projection,
        } => PhysicalOp::Project {
            input: Box::new(plan_depth(algebra, pc)?),
            projection: projection.clone(),
        },
        GraphPattern::Group {
            inner,
            group_vars,
            aggregations,
        } => PhysicalOp::Group {
            input: Box::new(plan_depth(inner, pc)?),
            group_vars: group_vars.clone(),
            aggregations: aggregations.clone(),
        },
        GraphPattern::Project { inner, projection } => PhysicalOp::Project {
            input: Box::new(plan_depth(inner, pc)?),
            projection: projection.clone(),
        },
        GraphPattern::Distinct(inner) => PhysicalOp::Distinct(Box::new(plan_depth(inner, pc)?)),
        GraphPattern::Reduced(inner) => PhysicalOp::Reduced(Box::new(plan_depth(inner, pc)?)),
        GraphPattern::OrderBy { inner, conditions } => PhysicalOp::OrderBy {
            input: Box::new(plan_depth(inner, pc)?),
            conditions: conditions.clone(),
        },
        GraphPattern::Slice {
            inner,
            start,
            length,
        } => PhysicalOp::Slice {
            input: Box::new(plan_depth(inner, pc)?),
            start: *start,
            length: *length,
        },
        GraphPattern::Service {
            silent,
            endpoint,
            inner,
        } => {
            // 批 CE-A1（ADR-CE2）：端点 TermPat 原样保留（变量端点逐行解析
            // 在执行面）；inner 经 plan_depth 计划化，执行期序列化回文本
            PhysicalOp::Service {
                silent: *silent,
                endpoint: endpoint.clone(),
                inner: Box::new(plan_depth(inner, pc)?),
            }
        }
        GraphPattern::Empty => PhysicalOp::Empty,
        // 脊柱六形态不可达（plan_depth 已展开）；递归等价性防御
        GraphPattern::Filter { .. }
        | GraphPattern::LeftJoin { .. }
        | GraphPattern::Join(..)
        | GraphPattern::Union(..)
        | GraphPattern::Minus(..)
        | GraphPattern::Extend { .. }
        | GraphPattern::SemiJoin { .. }
        | GraphPattern::AntiJoin { .. } => plan_depth(p, pc)?,
    })
}

/// Enumeration work can exceed its output cardinality. Check cancellation and
/// deadlines before whitelist insertion or visiting each candidate, without
/// charging nonmatching candidates against the materialized-row budget.
fn graph_enumeration_checkpoint<G: Graph>(ctx: &ExecCtx<'_, G>) -> Result<(), ExprError> {
    let mut cancelled = false;
    crate::exec::guard::check(&mut cancelled)?;
    if WallInstant::now() > ctx.exec_deadline {
        return Err(ExprError::ResourceLimit(format!(
            "查询超墙钟上限，服务端终止（MAX_EXEC_WALLCLOCK={:?}）",
            MAX_EXEC_WALLCLOCK
        )));
    }
    Ok(())
}

pub(crate) fn graph_binding_var(graph: &GraphName) -> Option<&Variable> {
    match graph {
        GraphName::Variable(var) => Some(var),
        GraphName::Enumerate { backfill } => backfill.as_ref(),
        _ => None,
    }
}

fn graph_identity(graph: &GraphName) -> PhysicalOp {
    match graph {
        GraphName::Default | GraphName::DefaultSource(_) => PhysicalOp::Empty,
        _ => PhysicalOp::GraphNames {
            graph: graph.clone(),
        },
    }
}

/// BGP 按序折叠为 IndexNestedLoop 二元 join 链（~~WCOJ 多路 join 是 v3~~——
/// 批 CE-A1 起环形路由落地，P2 #17 移门回拉）。
/// 批 K T1：execute_inner 的 Join 左深链已迭代化（ADR-K1），批 J 元素数护栏
/// （MAX_BGP_ELEMS=128）随之移除——折叠本身迭代（iter.fold），不再存在
/// 「execute 对 Join 链递归深度」面（Debt #56 根治）。
/// 批 CE-A1（P2 #17）：环形路由前置——GYO 环核识别（optimize::ring）+
/// AGM×4 严格优于二元链估计时，环核改写 `PhysicalOp::Leapfrog` 单节点，
/// 悬垂/非环原子照常折叠回二元链（Join 左 = Leapfrog 产物，keys 回填同
/// BE 机制）；`pc.wcoj=false`（ExecConfig.disable_wcoj）= 路由关闭对拍通道。
fn detect_routable_ring(
    pats: &[TriplePattern],
    graph: &GraphName,
    pc: &PlanCtx,
) -> Option<crate::optimize::ring::Ring> {
    if !pc.wcoj {
        return None;
    }
    let ring = crate::optimize::ring::detect_ring(pats)?;
    let stats_graph = if matches!(graph, GraphName::Default) {
        pc.default_opt_graph
    } else {
        graph
    };
    crate::optimize::cbo::cost::should_route_wcoj_ring(
        &ring,
        pc.est,
        pc.est.stats_provider(),
        stats_graph,
        true,
        &crate::optimize::cbo::CostWeights::default(),
    )
    .then_some(ring)
}

fn will_route_ring(pats: &[TriplePattern], graph: &GraphName, pc: &PlanCtx) -> bool {
    detect_routable_ring(pats, graph, pc).is_some()
}

/// #143：`Join(left, right)` 物理计划构建。
fn shared_sorted_keys(left: &PhysicalOp, right: &PhysicalOp) -> Vec<Variable> {
    let left_vars = op_output_vars(left);
    let right_vars = op_output_vars(right);
    let mut shared: Vec<Variable> = left_vars
        .intersection(&right_vars)
        .cloned()
        .map(Variable)
        .collect();
    shared.sort_by(|a, b| a.0.cmp(&b.0));
    shared
}

fn plan_semi_join(
    left: PhysicalOp,
    right_pat: &GraphPattern,
    graph: &GraphName,
    use_default_planner: bool,
    anti: bool,
    pc: &PlanCtx,
) -> Result<PhysicalOp, QueryError> {
    let right = if use_default_planner {
        plan_depth(right_pat, pc)?
    } else {
        plan_with_graph_depth(right_pat, graph, pc)?
    };
    let keys = shared_sorted_keys(&left, &right);
    Ok(if anti {
        PhysicalOp::AntiJoin {
            left: Box::new(left),
            right: Box::new(right),
            keys,
            graph: graph.clone(),
        }
    } else {
        PhysicalOp::SemiJoin {
            left: Box::new(left),
            right: Box::new(right),
            keys,
            graph: graph.clone(),
        }
    })
}

/// 若右支为非空 BGP 且不路由环形 LFTJ，则将 BGP 模式逐项左深折叠到 `left` 上，
/// 使前置 `VALUES`/`Join` 已绑定变量逐跳回填 `keys` 并激活索引下推与直查；
/// 否则按图上下文计划 `right` 并通过 `op_output_vars` 交集回填确定性共享键。
/// 判断 `left` 是否允许将多三元组右 BGP 左深折叠下推键值：
/// - 仅限轻量单叶/小种子：`Values`（`rows.len() <= 64`）、`GraphNames`、`IndexScan`、`IndexRangeScan`
///   （严禁 `Empty` 与 `Values(>64)`，保留 `Join(Empty, Bgp)` 允许右 BGP 激活 `VecInl`）；
/// - 且 `pats` 中**每一跳**须至少与当前累积已绑定变量 `bound` 共享一个变量，严禁折叠引入无共享键笛卡尔积：
///   - `WD_C2` 的 `Join(IndexScan(legalName), Bgp([jobTitle, ...]))` 首跳无共享键 → 拒绝折叠，完整保留灌木；
///   - `N2`/`T1` 的 `Join(IndexScan(eventId), Bgp([NEXT, NEXT, eventId, eventId]))` 逐跳连通 → 左深折叠保留流式 `INL` + `LIMIT` 早停。
#[inline]
fn can_fold_bgp_onto_seed(left: &PhysicalOp, pats: &[TriplePattern]) -> bool {
    let is_light_seed = match left {
        PhysicalOp::Values { rows, .. } => rows.len() <= 64,
        PhysicalOp::GraphNames { .. }
        | PhysicalOp::IndexScan { .. }
        | PhysicalOp::IndexRangeScan { .. } => true,
        _ => false,
    };
    if !is_light_seed {
        return false;
    }
    let mut bound = op_output_vars(left);
    for pat in pats {
        let s_var = match &pat.s {
            crate::ast::TermPat::Var(v) => Some(v.as_str()),
            _ => None,
        };
        let o_var = match &pat.o {
            crate::ast::TermPat::Var(v) => Some(v.as_str()),
            _ => None,
        };
        let p_var = match &pat.p {
            crate::ast::PredicatePat::Path(crate::ast::PathExpr::Iri(v)) => v.strip_prefix('?'),
            _ => None,
        };
        let connected = s_var.is_some_and(|v| bound.contains(v))
            || o_var.is_some_and(|v| bound.contains(v))
            || p_var.is_some_and(|v| bound.contains(v));
        if !connected {
            return false;
        }
        if let Some(v) = s_var {
            bound.insert(v.to_string());
        }
        if let Some(v) = o_var {
            bound.insert(v.to_string());
        }
        if let Some(v) = p_var {
            bound.insert(v.to_string());
        }
    }
    true
}

fn plan_join(
    left: PhysicalOp,
    right_pat: &GraphPattern,
    graph: &GraphName,
    use_default_planner: bool,
    pc: &PlanCtx,
) -> Result<PhysicalOp, QueryError> {
    if let GraphPattern::Bgp(pats) = right_pat {
        if !pats.is_empty()
            && (pats.len() == 1 || can_fold_bgp_onto_seed(&left, pats))
            && !will_route_ring(pats, graph, pc)
        {
            return Ok(pats.iter().fold(left, |acc, pat| {
                let shared = bgp_shared_keys(&acc, pat);
                PhysicalOp::Join {
                    left: Box::new(acc),
                    right: Box::new(plan_pattern(pat, graph)),
                    algorithm: join::JoinAlgorithm::IndexNestedLoop { keys: shared },
                }
            }));
        }
    }
    let right = if use_default_planner {
        plan_depth(right_pat, pc)?
    } else {
        plan_with_graph_depth(right_pat, graph, pc)?
    };
    let shared = shared_sorted_keys(&left, &right);
    Ok(PhysicalOp::Join {
        left: Box::new(left),
        right: Box::new(right),
        algorithm: join::JoinAlgorithm::IndexNestedLoop { keys: shared },
    })
}

fn plan_bgp(
    pats: &[TriplePattern],
    graph: &GraphName,
    pc: &PlanCtx,
) -> Result<PhysicalOp, QueryError> {
    // 环形路由（环核整体换成 Leapfrog 叶 + 其余原子围绕折叠）
    if let Some(ring) = detect_routable_ring(pats, graph, pc) {
        let leapfrog = PhysicalOp::Leapfrog {
            atoms: ring.atoms.clone(),
            var_order: ring.var_order,
            graph: graph.clone(),
        };
        // 非环原子（悬垂/链）围绕 Leapfrog 折叠——共享键回填同 BE
        let rest: Vec<&TriplePattern> = pats
            .iter()
            .filter(|p| !ring.atoms.iter().any(|a| a == *p))
            .collect();
        return Ok(rest.into_iter().fold(leapfrog, |acc, pat| {
            let shared = bgp_shared_keys(&acc, pat);
            PhysicalOp::Join {
                left: Box::new(acc),
                right: Box::new(plan_pattern(pat, graph)),
                algorithm: join::JoinAlgorithm::IndexNestedLoop { keys: shared },
            }
        }));
    }
    let mut iter = pats.iter();
    let Some(first) = iter.next() else {
        return Ok(graph_identity(graph));
    };
    let first = plan_pattern(first, graph);
    // 批 BE（ADR-BE1）：BGP 折叠 Join 回填相邻共享键（acc 累积变量 ∩ 当前
    // 模式变量——纯结构计算无需统计，序已由 reorder 定；批 D「keys 由 T5
    // 优化器回填」挂账清偿）。执行侧 IndexNestedLoop 带 keys 时右支非
    // IndexScan 走 hash 路径（execute_join）；IndexScan 维持索引下推优先
    Ok(iter.fold(first, |acc, pat| {
        let shared = bgp_shared_keys(&acc, pat);
        PhysicalOp::Join {
            left: Box::new(acc),
            right: Box::new(plan_pattern(pat, graph)),
            algorithm: join::JoinAlgorithm::IndexNestedLoop { keys: shared },
        }
    }))
}

/// 相邻折叠的共享键：左子树产出变量 ∩ 当前模式变量（批 BE ADR-BE1；#143 剥离 `?p` 前导 `?`）
fn bgp_shared_keys(left: &PhysicalOp, pat: &TriplePattern) -> Vec<Variable> {
    let produced = op_output_vars(left);
    let mut keys = Vec::new();
    let mut push_if_shared = |v: &str| {
        if produced.contains(v) && !keys.iter().any(|k: &Variable| k.0 == v) {
            keys.push(Variable(v.to_string()));
        }
    };
    if let crate::ast::TermPat::Var(v) = &pat.s {
        push_if_shared(v);
    }
    if let crate::ast::TermPat::Var(v) = &pat.o {
        push_if_shared(v);
    }
    if let crate::ast::PredicatePat::Path(crate::ast::PathExpr::Iri(v)) = &pat.p {
        if let Some(pvar) = v.strip_prefix('?') {
            push_if_shared(pvar);
        }
    }
    keys
}

/// 单模式计划（T6）：复杂属性路径（`PredicatePat::Path` 且非解析器的 `"?v"` 变量谓语
/// 占位编码）路由 `PathScan`，其余走 `IndexScan`
fn plan_pattern(pat: &TriplePattern, graph: &GraphName) -> PhysicalOp {
    // 批 AD（ADR-AD1）：rena:knn 属性函数路由——宾语须字面量 "v1,...|k"（参数
    // 自含纯叶子；Var 宾语/BIND 形态属其二）；主语须变量（score 约定输出名）
    if let PredicatePat::Iri(iri) = &pat.p {
        if iri == RENA_KNN {
            if let (TermPat::Var(v), TermPat::Literal(lex, None, None, None)) = (&pat.s, &pat.o) {
                if let Some((query_vec, k, field)) = parse_knn_arg(lex) {
                    return PhysicalOp::KnnScan {
                        node_var: v.clone(),
                        query_vec,
                        k,
                        graph: graph.clone(),
                        field,
                    };
                }
            }
            // 形态不符 → 零行（fail-closed 不 panic：属性函数参数词法/形态错误
            // 按零匹配处理，与 UnknownFunction 400 语义不同的表值语义）。
            // 注意不可用 Empty（= 空模式的**一行空解**语义，normalize.rs）——
            // 空 Values 才是零行
            return PhysicalOp::Values {
                vars: vec![],
                rows: vec![],
            };
        }
    }
    // 批 AH（ADR-AH1/AH3）：rena:knn_ann 近似路径路由——宾语字面量
    // "v1,...|k|ef"（ef 段缺省 = RENA_KNN_ANN_DEFAULT_EF）；主语须变量、
    // score 约定输出名同批 AD；形态不符 → 零行（同上 fail-closed 口径）
    if let PredicatePat::Iri(iri) = &pat.p {
        if iri == RENA_KNN_ANN {
            if let (TermPat::Var(v), TermPat::Literal(lex, None, None, None)) = (&pat.s, &pat.o) {
                if let Some((query_vec, k, ef, field)) = parse_knn_ann_arg(lex) {
                    return PhysicalOp::KnnAnnScan {
                        node_var: v.clone(),
                        query_vec,
                        k,
                        ef,
                        graph: graph.clone(),
                        field,
                    };
                }
            }
            return PhysicalOp::Values {
                vars: vec![],
                rows: vec![],
            };
        }
    }
    // 批 AO（ADR-AO2）：rena:ppr 路由——宾语字面量 "seed1,seed2,...|damping|p1,p2"
    //（damping 段缺省 = PPR_DEFAULT_DAMPING；批 BA ADR-BA1 第三段谓语白名单
    // 可缺省 = 全谓语）；主语须变量、score 约定输出名（?rena_score，PPR 归一
    // 分降序）；形态不符 → 零行（同上 fail-closed 口径）
    if let PredicatePat::Iri(iri) = &pat.p {
        if iri == ppr::RENA_PPR {
            if let (TermPat::Var(v), TermPat::Literal(lex, None, None, None)) = (&pat.s, &pat.o) {
                if let Some((seed_spec, damping, preds)) = ppr::parse_ppr_arg_spec(lex) {
                    let (seeds, seed_var) = match seed_spec {
                        ppr::PprSeedSpec::Iris(s) => (s, None),
                        ppr::PprSeedSpec::Var(sv) => (Vec::new(), Some(sv)),
                    };
                    return PhysicalOp::PprScan {
                        node_var: v.clone(),
                        seeds,
                        seed_var,
                        damping,
                        preds,
                        graph: graph.clone(),
                    };
                }
            }
            return PhysicalOp::Values {
                vars: vec![],
                rows: vec![],
            };
        }
    }
    // 批 AQ（ADR-AQ3）：rena:score 路由——宾语字面量 "name@version"（模型
    // 标识，trim 非空）；主语须变量（?rena_score 约定输出名）；形态不符 →
    // 零行（同批 AD/AH/AO fail-closed 口径）。**模型未注册/未注入不是形态
    // 错误**——执行期 ScorerNotFound 报错（不静默，深查 §6.1），plan 期
    // 不校验（注入态对 plan 不可见）
    if let PredicatePat::Iri(iri) = &pat.p {
        if iri == RENA_SCORE {
            if let (TermPat::Var(v), TermPat::Literal(lex, None, None, None)) = (&pat.s, &pat.o) {
                let model = lex.trim();
                if !model.is_empty() {
                    return PhysicalOp::ScoreScan {
                        node_var: v.clone(),
                        model: model.to_string(),
                        graph: graph.clone(),
                    };
                }
            }
            return PhysicalOp::Values {
                vars: vec![],
                rows: vec![],
            };
        }
    }
    // 批 BS（ADR-BS7）：rena:bestCandidate 路由——宾语字面量 "S_IRI|P_IRI"
    //（两段 IRI 以 `|` 分隔——`|` 是 IRIREF 禁字符，分隔无歧义）；主语须
    // 变量（?obj 输出 + ?rena_score = confidence 约定名）；形态不符 → 零行
    //（同批 AD/AH/AO/AQ fail-closed 口径——不可用 Empty 一行空解坑）
    if let PredicatePat::Iri(iri) = &pat.p {
        if iri == RENA_BEST_CANDIDATE {
            if let (TermPat::Var(v), TermPat::Literal(lex, None, None, None)) = (&pat.s, &pat.o) {
                if let Some((s, p)) = parse_best_candidate_arg(lex) {
                    return PhysicalOp::BestCandidateScan {
                        node_var: v.clone(),
                        subject: s,
                        predicate: p,
                        graph: graph.clone(),
                    };
                }
            }
            return PhysicalOp::Values {
                vars: vec![],
                rows: vec![],
            };
        }
    }
    if let PredicatePat::Path(p) = &pat.p {
        // 变量谓语（解析器编码为 PathExpr::Iri("?v") 占位）仍走 IndexScan 绑定谓语变量
        let var_pred = matches!(p, PathExpr::Iri(v) if v.starts_with('?'));
        if !var_pred {
            return PhysicalOp::PathScan {
                subject: pat.s.clone(),
                path: p.clone(),
                object: pat.o.clone(),
                graph: graph.clone(),
            };
        }
    }
    PhysicalOp::IndexScan {
        pattern: pat.clone(),
        graph: graph.clone(),
    }
}

/// Join 脊柱内 ScoreScan 计数（批 AZ，ADR-AZ1）：仅沿 Join 节点下行展开
/// （左深链 + 右嵌套），非 Join 子树（LeftJoin/Group/子查询等）不计——
/// 其内部的 Join 由 rewrite 递归各自处理
fn count_score_scans(op: &PhysicalOp) -> usize {
    // 批 AZ 热修：Join 脊柱深度无界（大 BGP 折叠链）——显式栈迭代（批 K 先例）
    let mut n = 0;
    let mut stack: Vec<&PhysicalOp> = vec![op];
    while let Some(o) = stack.pop() {
        match o {
            PhysicalOp::Join { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::ScoreScan { .. } => n += 1,
            _ => {}
        }
    }
    n
}

/// Join 脊柱空侧塌缩（批 AZ）：摘出 ScoreScan 后某侧无剩余节点时以对侧
/// 为剩余树——Empty 语义本 = 一行空解（Join(Empty, X) ≡ X），塌缩语义正确
fn collapse_join(a: PhysicalOp, b: PhysicalOp, algorithm: join::JoinAlgorithm) -> PhysicalOp {
    match (a, b) {
        (PhysicalOp::Empty, x) => x,
        (x, PhysicalOp::Empty) => x,
        (a, b) => PhysicalOp::Join {
            left: Box::new(a),
            right: Box::new(b),
            algorithm,
        },
    }
}

/// Join 脊柱展开摘出 ScoreScan（批 AZ，ADR-AZ1）——调用方保证脊柱内恰一个
/// ScoreScan（count == 1）。返回 (剩余树, ScorePipe 构造参数)。剩余树恒非
/// Empty 语义节点：Join 脊柱 ≥2 叶、摘 1 后 ≥1；单叶 ScoreScan 臂的 Empty
/// 占位经 collapse_join 被对侧塌缩。非 Join 子树（无 ScoreScan 侧）经
/// rewrite_score_joins 递归（下层恰-1 形态仍被优化）
fn extract_score_scan(op: PhysicalOp) -> (PhysicalOp, (String, String, GraphName)) {
    // 批 AZ 热修：Join 脊柱单路径下行迭代化——帧 = (对侧, algorithm, 对侧是否左)。
    // 下行方向决定重组外侧（左下行 → 对侧右在外；右下行 → 对侧左在外——与
    // 递归版 collapse 参数序逐字同构）。对侧在重组期经 rewrite_score_joins
    // 有界改写（BGP 折叠对侧恒叶；显式 join 对侧为括号组子树——其内部脊柱
    // 经该函数自身的工作栈迭代处理，递归深度 = 组嵌套 parser 封顶）
    let mut frames: Vec<(PhysicalOp, join::JoinAlgorithm, bool)> = Vec::new();
    let mut cur = op;
    let spec;
    loop {
        match cur {
            PhysicalOp::ScoreScan {
                node_var,
                model,
                graph,
            } => {
                spec = (node_var, model, graph);
                break;
            }
            PhysicalOp::Join {
                left,
                right,
                algorithm,
            } => {
                if count_score_scans(&left) >= 1 {
                    frames.push((*right, algorithm, false));
                    cur = *left;
                } else {
                    frames.push((*left, algorithm, true));
                    cur = *right;
                }
            }
            // 不可达：count == 1 前置保证下行只在 Join 脊柱（防御返回——与
            // 递归版同口径）
            other => return (other, (String::new(), String::new(), GraphName::Default)),
        }
    }
    // 自底向上重组：rest 从 Empty 起，逐层 collapse（对侧已改写）
    let mut rest = PhysicalOp::Empty;
    for (side, algorithm, side_is_left) in frames.into_iter().rev() {
        let side = rewrite_score_joins(side);
        rest = if side_is_left {
            collapse_join(side, rest, algorithm)
        } else {
            collapse_join(rest, side, algorithm)
        };
    }
    (rest, spec)
}

/// 批 AZ（ADR-AZ1）：模式 A 候选流改写 pass——Join 脊柱内恰一个 ScoreScan
/// 时摘出为 ScorePipe{input: 剩余树}（符号侧候选流只打候选，打分数
/// c′ ≤ N 恒不劣——恒改写裁决）。≥2 个本层不改写（多 score 的 ?rena_score
/// 冲突 join 语义逐字保留），但左右子 Join 递归时其内部恰-1 形态仍被优化；
/// 0 个原样递归。递归面 = 全部含子节点形态（Join 等价改写与上下文无关）；
/// LeftJoin/Minus 节点本身不改写（非 Join 语义——OPTIONAL score 形态保持
/// ScoreScan 右支现状）。接线点 = execute_algebra_full 的 plan 后 execute 前
fn wrap_semi_join(
    left: PhysicalOp,
    right: PhysicalOp,
    keys: Vec<Variable>,
    graph: GraphName,
    anti: bool,
) -> PhysicalOp {
    if anti {
        PhysicalOp::AntiJoin {
            left: Box::new(left),
            right: Box::new(right),
            keys,
            graph,
        }
    } else {
        PhysicalOp::SemiJoin {
            left: Box::new(left),
            right: Box::new(right),
            keys,
            graph,
        }
    }
}

/// （单源——update WHERE / SHACL·SRL 桥全路径统一获得）
pub fn rewrite_score_joins(op: PhysicalOp) -> PhysicalOp {
    // 批 AZ 热修：工作栈复刻原递归序（defunctionalization——Down 展开 /
    // Build 重组双态；每个 Down 恰产一结果、每个 Build 按元数弹出重组）。
    // 逐调用点行为与递归版逐字同构：Join 恰-1 特例在 Down 期检查（触发即
    // extract + 直推结果——不再递归其 input，同原 return 语义）；子节点
    // 求值序 = 原递归左先右后（栈逆序压入）。深 BIND/Join/Minus 脊柱
    // （10k 级，批 K 校准前提）不再依赖调用栈——批 AZ 引入的递归回归根治
    #[allow(clippy::large_enum_variant)]
    enum SWork {
        Down(PhysicalOp),
        Filter {
            expr: Expr,
            graph: GraphName,
        },
        Extend {
            var: Variable,
            expr: Expr,
            graph: GraphName,
        },
        Join {
            algorithm: join::JoinAlgorithm,
        },
        Union,
        Minus {
            graph: GraphName,
        },
        SemiJoin {
            keys: Vec<Variable>,
            graph: GraphName,
            anti: bool,
        },
        LeftJoin {
            expr: Option<Expr>,
            graph: GraphName,
        },
        Group {
            group_vars: Vec<Variable>,
            aggregations: Vec<(Variable, AggExpr)>,
        },
        Project {
            projection: Vec<Variable>,
        },
        Distinct,
        Reduced,
        OrderBy {
            conditions: Vec<(Expr, bool)>,
        },
        Slice {
            start: usize,
            length: Option<usize>,
        },
        Service {
            silent: bool,
            endpoint: TermPat,
        },
        BackfillGraphVar {
            var: Variable,
            hidden: Variable,
        },
        ScorePipe {
            node_var: String,
            model: String,
            graph: GraphName,
        },
        PprPipe {
            node_var: String,
            seed_var: String,
            damping: f64,
            preds: Option<Vec<String>>,
            graph: GraphName,
        },
        ForEachGraph {
            graph: GraphName,
        },
    }
    let mut stack: Vec<SWork> = vec![SWork::Down(op)];
    let mut out: Vec<PhysicalOp> = Vec::new();
    while let Some(w) = stack.pop() {
        match w {
            SWork::Down(op) => {
                // 特例：Join 且脊柱内恰一 ScoreScan → extract（原函数首检查）
                if matches!(op, PhysicalOp::Join { .. }) && count_score_scans(&op) == 1 {
                    let (rest, (node_var, model, graph)) = extract_score_scan(op);
                    out.push(PhysicalOp::ScorePipe {
                        input: Box::new(rest),
                        node_var,
                        model,
                        graph,
                    });
                    continue;
                }
                match op {
                    PhysicalOp::Join {
                        left,
                        right,
                        algorithm,
                    } => {
                        stack.push(SWork::Join { algorithm });
                        stack.push(SWork::Down(*right));
                        stack.push(SWork::Down(*left));
                    }
                    PhysicalOp::Filter { input, expr, graph } => {
                        stack.push(SWork::Filter { expr, graph });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::Extend {
                        input,
                        var,
                        expr,
                        graph,
                    } => {
                        stack.push(SWork::Extend { var, expr, graph });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::LeftJoin {
                        left,
                        right,
                        expr,
                        graph,
                    } => {
                        stack.push(SWork::LeftJoin { expr, graph });
                        stack.push(SWork::Down(*right));
                        stack.push(SWork::Down(*left));
                    }
                    PhysicalOp::Minus { left, right, graph } => {
                        stack.push(SWork::Minus { graph });
                        stack.push(SWork::Down(*right));
                        stack.push(SWork::Down(*left));
                    }
                    PhysicalOp::SemiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        stack.push(SWork::SemiJoin {
                            keys,
                            graph,
                            anti: false,
                        });
                        stack.push(SWork::Down(*right));
                        stack.push(SWork::Down(*left));
                    }
                    PhysicalOp::AntiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        stack.push(SWork::SemiJoin {
                            keys,
                            graph,
                            anti: true,
                        });
                        stack.push(SWork::Down(*right));
                        stack.push(SWork::Down(*left));
                    }
                    PhysicalOp::Union(l, r) => {
                        stack.push(SWork::Union);
                        stack.push(SWork::Down(*r));
                        stack.push(SWork::Down(*l));
                    }
                    PhysicalOp::Group {
                        input,
                        group_vars,
                        aggregations,
                    } => {
                        stack.push(SWork::Group {
                            group_vars,
                            aggregations,
                        });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::Project { input, projection } => {
                        stack.push(SWork::Project { projection });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::Distinct(inner) => {
                        stack.push(SWork::Distinct);
                        stack.push(SWork::Down(*inner));
                    }
                    PhysicalOp::Reduced(inner) => {
                        stack.push(SWork::Reduced);
                        stack.push(SWork::Down(*inner));
                    }
                    PhysicalOp::OrderBy { input, conditions } => {
                        stack.push(SWork::OrderBy { conditions });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::Slice {
                        input,
                        start,
                        length,
                    } => {
                        stack.push(SWork::Slice { start, length });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::Service {
                        silent,
                        endpoint,
                        inner,
                    } => {
                        stack.push(SWork::Service { silent, endpoint });
                        stack.push(SWork::Down(*inner));
                    }
                    PhysicalOp::BackfillGraphVar { input, var, hidden } => {
                        stack.push(SWork::BackfillGraphVar { var, hidden });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::ForEachGraph { graph, inner } => {
                        stack.push(SWork::ForEachGraph { graph });
                        stack.push(SWork::Down(*inner));
                    }
                    PhysicalOp::ScorePipe {
                        input,
                        node_var,
                        model,
                        graph,
                    } => {
                        stack.push(SWork::ScorePipe {
                            node_var,
                            model,
                            graph,
                        });
                        stack.push(SWork::Down(*input));
                    }
                    PhysicalOp::PprPipe {
                        input,
                        node_var,
                        seed_var,
                        damping,
                        preds,
                        graph,
                    } => {
                        stack.push(SWork::PprPipe {
                            node_var,
                            seed_var,
                            damping,
                            preds,
                            graph,
                        });
                        stack.push(SWork::Down(*input));
                    }
                    // 真叶（IndexScan/Knn 族/Ppr/ScoreScan/Values/PathScan/
                    // Empty）原样
                    leaf => out.push(leaf),
                }
            }
            SWork::Filter { expr, graph } => {
                let i = out.pop().expect("rewrite score: filter input");
                out.push(PhysicalOp::Filter {
                    input: Box::new(i),
                    expr,
                    graph,
                });
            }
            SWork::Extend { var, expr, graph } => {
                let i = out.pop().expect("rewrite score: extend input");
                out.push(PhysicalOp::Extend {
                    input: Box::new(i),
                    var,
                    expr,
                    graph,
                });
            }
            SWork::Join { algorithm } => {
                let r = out.pop().expect("rewrite score: join right");
                let l = out.pop().expect("rewrite score: join left");
                out.push(PhysicalOp::Join {
                    left: Box::new(l),
                    right: Box::new(r),
                    algorithm,
                });
            }
            SWork::Union => {
                let r = out.pop().expect("rewrite score: union right");
                let l = out.pop().expect("rewrite score: union left");
                out.push(PhysicalOp::Union(Box::new(l), Box::new(r)));
            }
            SWork::Minus { graph } => {
                let r = out.pop().expect("rewrite score: minus right");
                let l = out.pop().expect("rewrite score: minus left");
                out.push(PhysicalOp::Minus {
                    left: Box::new(l),
                    right: Box::new(r),
                    graph,
                });
            }
            SWork::SemiJoin { keys, graph, anti } => {
                let r = out.pop().expect("rewrite score: semijoin right");
                let l = out.pop().expect("rewrite score: semijoin left");
                out.push(wrap_semi_join(l, r, keys, graph, anti));
            }
            SWork::LeftJoin { expr, graph } => {
                let r = out.pop().expect("rewrite score: leftjoin right");
                let l = out.pop().expect("rewrite score: leftjoin left");
                out.push(PhysicalOp::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr,
                    graph,
                });
            }
            SWork::Group {
                group_vars,
                aggregations,
            } => {
                let i = out.pop().expect("rewrite score: group input");
                out.push(PhysicalOp::Group {
                    input: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
            SWork::Project { projection } => {
                let i = out.pop().expect("rewrite score: project input");
                out.push(PhysicalOp::Project {
                    input: Box::new(i),
                    projection,
                });
            }
            SWork::Distinct => {
                let i = out.pop().expect("rewrite score: distinct input");
                out.push(PhysicalOp::Distinct(Box::new(i)));
            }
            SWork::Reduced => {
                let i = out.pop().expect("rewrite score: reduced input");
                out.push(PhysicalOp::Reduced(Box::new(i)));
            }
            SWork::OrderBy { conditions } => {
                let i = out.pop().expect("rewrite score: orderby input");
                out.push(PhysicalOp::OrderBy {
                    input: Box::new(i),
                    conditions,
                });
            }
            SWork::Slice { start, length } => {
                let i = out.pop().expect("rewrite score: slice input");
                out.push(PhysicalOp::Slice {
                    input: Box::new(i),
                    start,
                    length,
                });
            }
            SWork::Service { silent, endpoint } => {
                let i = out.pop().expect("rewrite score: service input");
                out.push(PhysicalOp::Service {
                    silent,
                    endpoint,
                    inner: Box::new(i),
                });
            }
            SWork::BackfillGraphVar { var, hidden } => {
                let i = out.pop().expect("rewrite score: backfill input");
                out.push(PhysicalOp::BackfillGraphVar {
                    input: Box::new(i),
                    var,
                    hidden,
                });
            }
            SWork::ScorePipe {
                node_var,
                model,
                graph,
            } => {
                let i = out.pop().expect("rewrite score: pipe input");
                out.push(PhysicalOp::ScorePipe {
                    input: Box::new(i),
                    node_var,
                    model,
                    graph,
                });
            }
            SWork::PprPipe {
                node_var,
                seed_var,
                damping,
                preds,
                graph,
            } => {
                let i = out.pop().expect("rewrite score: ppr_pipe input");
                out.push(PhysicalOp::PprPipe {
                    input: Box::new(i),
                    node_var,
                    seed_var,
                    damping,
                    preds,
                    graph,
                });
            }
            SWork::ForEachGraph { graph } => {
                let i = out.pop().expect("rewrite score: for_each_graph inner");
                out.push(PhysicalOp::ForEachGraph {
                    graph,
                    inner: Box::new(i),
                });
            }
        }
    }
    out.pop().expect("rewrite score: final result")
}

fn contains_var_ppr_in_join_spine(op: &PhysicalOp) -> bool {
    let mut stack = vec![op];
    while let Some(o) = stack.pop() {
        match o {
            PhysicalOp::Join { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::PprScan {
                seed_var: Some(_), ..
            } => return true,
            _ => {}
        }
    }
    false
}

fn collect_join_spine(op: PhysicalOp) -> Vec<(PhysicalOp, Option<join::JoinAlgorithm>)> {
    enum Step {
        Visit(PhysicalOp, Option<join::JoinAlgorithm>),
    }
    let mut items = Vec::new();
    let mut stack = vec![Step::Visit(op, None)];
    while let Some(Step::Visit(cur, cur_alg)) = stack.pop() {
        match cur {
            PhysicalOp::Join {
                left,
                right,
                algorithm,
            } => {
                // Push right first so left is visited first; attach edge algorithm to right.
                stack.push(Step::Visit(*right, Some(algorithm)));
                stack.push(Step::Visit(*left, cur_alg));
            }
            leaf => items.push((leaf, cur_alg)),
        }
    }
    items
}

fn join_spine_items(mut items: Vec<(PhysicalOp, Option<join::JoinAlgorithm>)>) -> PhysicalOp {
    if items.is_empty() {
        return PhysicalOp::Empty;
    }
    let (mut acc, _) = items.remove(0);
    for (rhs, alg_opt) in items {
        let alg = alg_opt.unwrap_or_else(|| join::JoinAlgorithm::IndexNestedLoop { keys: vec![] });
        acc = PhysicalOp::Join {
            left: Box::new(acc),
            right: Box::new(rhs),
            algorithm: alg,
        };
    }
    acc
}

fn rewrite_ppr_join_spine(op: PhysicalOp) -> PhysicalOp {
    let mut items = collect_join_spine(op);
    for (item, _) in &mut items {
        let owned = std::mem::replace(item, PhysicalOp::Empty);
        *item = rewrite_ppr_pipes(owned);
    }
    loop {
        let Some(ppr_idx) = items.iter().position(|(item, _)| {
            matches!(
                item,
                PhysicalOp::PprScan {
                    seed_var: Some(_),
                    ..
                }
            )
        }) else {
            return join_spine_items(items);
        };
        let (ppr_op, ppr_alg) = items.remove(ppr_idx);
        let PhysicalOp::PprScan {
            node_var,
            seed_var: Some(sv),
            damping,
            preds,
            graph,
            ..
        } = ppr_op
        else {
            unreachable!();
        };

        // Transitive dependency expansion for variables contributing to `sv`.
        let item_vars: Vec<std::collections::HashSet<String>> = items
            .iter()
            .map(|(it, _)| {
                let mut vars = std::collections::HashSet::new();
                let mut ok = true;
                phys_produce_vars(it, &mut vars, &mut ok);
                match it {
                    PhysicalOp::Project { projection, .. } => {
                        for v in projection {
                            vars.insert(v.0.clone());
                        }
                    }
                    PhysicalOp::Group {
                        group_vars,
                        aggregations,
                        ..
                    } => {
                        for v in group_vars {
                            vars.insert(v.0.clone());
                        }
                        for (v, _) in aggregations {
                            vars.insert(v.0.clone());
                        }
                    }
                    _ => {}
                }
                vars.remove(RENA_KNN_SCORE_VAR);
                vars.remove(ppr::RENA_PPR_SCORE_VAR);
                vars
            })
            .collect();
        let mut needed_vars: std::collections::HashSet<String> =
            std::collections::HashSet::from([sv.clone()]);
        let mut is_producer = vec![false; items.len()];
        loop {
            let mut grew = false;
            for (idx, vars) in item_vars.iter().enumerate() {
                if !is_producer[idx]
                    && !vars.contains(&node_var)
                    && vars.iter().any(|v| needed_vars.contains(v))
                {
                    is_producer[idx] = true;
                    for v in vars {
                        if needed_vars.insert(v.clone()) {
                            grew = true;
                        }
                    }
                }
            }
            if !grew {
                break;
            }
        }

        if !is_producer.iter().any(|&p| p) {
            // Re-insert unchanged if no spine item produces `sv` (still try subsequent PprScan).
            let restored = PhysicalOp::PprScan {
                node_var,
                seeds: Vec::new(),
                seed_var: Some(sv),
                damping,
                preds,
                graph,
            };
            items.insert(ppr_idx, (restored, ppr_alg));
            return join_spine_items(items);
        }

        let mut producers = Vec::new();
        let mut consumers = Vec::new();
        for (idx, item) in items.into_iter().enumerate() {
            if is_producer[idx] {
                producers.push(item);
            } else {
                consumers.push(item);
            }
        }
        let seed_input = join_spine_items(producers);
        let pipe = PhysicalOp::PprPipe {
            input: Box::new(seed_input),
            node_var,
            seed_var: sv,
            damping,
            preds,
            graph,
        };
        let mut next_items = Vec::with_capacity(consumers.len() + 1);
        next_items.push((pipe, None));
        next_items.extend(consumers);
        items = next_items;
    }
}

/// Issue #138 / #137 §8.B：将消费前序算子变量种子的 `PprScan { seed_var: Some(v) }`
/// 折叠为单次 `PprPipe{input, ...}`（典型 `knn_ann -> ppr` 单请求管道）。
pub fn rewrite_ppr_pipes(op: PhysicalOp) -> PhysicalOp {
    #[allow(clippy::large_enum_variant)]
    enum RWork {
        Down(PhysicalOp),
        Filter {
            expr: Expr,
            graph: GraphName,
        },
        Extend {
            var: Variable,
            expr: Expr,
            graph: GraphName,
        },
        Join {
            algorithm: join::JoinAlgorithm,
        },
        Union,
        Minus {
            graph: GraphName,
        },
        SemiJoin {
            keys: Vec<Variable>,
            graph: GraphName,
            anti: bool,
        },
        LeftJoin {
            expr: Option<Expr>,
            graph: GraphName,
        },
        Group {
            group_vars: Vec<Variable>,
            aggregations: Vec<(Variable, AggExpr)>,
        },
        Project {
            projection: Vec<Variable>,
        },
        Distinct,
        Reduced,
        OrderBy {
            conditions: Vec<(Expr, bool)>,
        },
        Slice {
            start: usize,
            length: Option<usize>,
        },
        Service {
            silent: bool,
            endpoint: TermPat,
        },
        BackfillGraphVar {
            var: Variable,
            hidden: Variable,
        },
        ScorePipe {
            node_var: String,
            model: String,
            graph: GraphName,
        },
        PprPipe {
            node_var: String,
            seed_var: String,
            damping: f64,
            preds: Option<Vec<String>>,
            graph: GraphName,
        },
        ForEachGraph {
            graph: GraphName,
        },
    }
    let mut stack = vec![RWork::Down(op)];
    let mut out = Vec::new();
    while let Some(w) = stack.pop() {
        match w {
            RWork::Down(op) => {
                if matches!(op, PhysicalOp::Join { .. }) && contains_var_ppr_in_join_spine(&op) {
                    out.push(rewrite_ppr_join_spine(op));
                    continue;
                }
                match op {
                    PhysicalOp::Join {
                        left,
                        right,
                        algorithm,
                    } => {
                        stack.push(RWork::Join { algorithm });
                        stack.push(RWork::Down(*right));
                        stack.push(RWork::Down(*left));
                    }
                    PhysicalOp::Filter { input, expr, graph } => {
                        stack.push(RWork::Filter { expr, graph });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::Extend {
                        input,
                        var,
                        expr,
                        graph,
                    } => {
                        stack.push(RWork::Extend { var, expr, graph });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::LeftJoin {
                        left,
                        right,
                        expr,
                        graph,
                    } => {
                        stack.push(RWork::LeftJoin { expr, graph });
                        stack.push(RWork::Down(*right));
                        stack.push(RWork::Down(*left));
                    }
                    PhysicalOp::Minus { left, right, graph } => {
                        stack.push(RWork::Minus { graph });
                        stack.push(RWork::Down(*right));
                        stack.push(RWork::Down(*left));
                    }
                    PhysicalOp::SemiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        stack.push(RWork::SemiJoin {
                            keys,
                            graph,
                            anti: false,
                        });
                        stack.push(RWork::Down(*right));
                        stack.push(RWork::Down(*left));
                    }
                    PhysicalOp::AntiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        stack.push(RWork::SemiJoin {
                            keys,
                            graph,
                            anti: true,
                        });
                        stack.push(RWork::Down(*right));
                        stack.push(RWork::Down(*left));
                    }
                    PhysicalOp::Union(l, r) => {
                        stack.push(RWork::Union);
                        stack.push(RWork::Down(*r));
                        stack.push(RWork::Down(*l));
                    }
                    PhysicalOp::Group {
                        input,
                        group_vars,
                        aggregations,
                    } => {
                        stack.push(RWork::Group {
                            group_vars,
                            aggregations,
                        });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::Project { input, projection } => {
                        stack.push(RWork::Project { projection });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::Distinct(inner) => {
                        stack.push(RWork::Distinct);
                        stack.push(RWork::Down(*inner));
                    }
                    PhysicalOp::Reduced(inner) => {
                        stack.push(RWork::Reduced);
                        stack.push(RWork::Down(*inner));
                    }
                    PhysicalOp::OrderBy { input, conditions } => {
                        stack.push(RWork::OrderBy { conditions });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::Slice {
                        input,
                        start,
                        length,
                    } => {
                        stack.push(RWork::Slice { start, length });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::Service {
                        silent,
                        endpoint,
                        inner,
                    } => {
                        stack.push(RWork::Service { silent, endpoint });
                        stack.push(RWork::Down(*inner));
                    }
                    PhysicalOp::BackfillGraphVar { input, var, hidden } => {
                        stack.push(RWork::BackfillGraphVar { var, hidden });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::ForEachGraph { graph, inner } => {
                        stack.push(RWork::ForEachGraph { graph });
                        stack.push(RWork::Down(*inner));
                    }
                    PhysicalOp::ScorePipe {
                        input,
                        node_var,
                        model,
                        graph,
                    } => {
                        stack.push(RWork::ScorePipe {
                            node_var,
                            model,
                            graph,
                        });
                        stack.push(RWork::Down(*input));
                    }
                    PhysicalOp::PprPipe {
                        input,
                        node_var,
                        seed_var,
                        damping,
                        preds,
                        graph,
                    } => {
                        stack.push(RWork::PprPipe {
                            node_var,
                            seed_var,
                            damping,
                            preds,
                            graph,
                        });
                        stack.push(RWork::Down(*input));
                    }
                    leaf => out.push(leaf),
                }
            }
            RWork::Filter { expr, graph } => {
                let i = out.pop().expect("rewrite ppr: filter input");
                out.push(PhysicalOp::Filter {
                    input: Box::new(i),
                    expr,
                    graph,
                });
            }
            RWork::Extend { var, expr, graph } => {
                let i = out.pop().expect("rewrite ppr: extend input");
                out.push(PhysicalOp::Extend {
                    input: Box::new(i),
                    var,
                    expr,
                    graph,
                });
            }
            RWork::Join { algorithm } => {
                let r = out.pop().expect("rewrite ppr: join right");
                let l = out.pop().expect("rewrite ppr: join left");
                out.push(PhysicalOp::Join {
                    left: Box::new(l),
                    right: Box::new(r),
                    algorithm,
                });
            }
            RWork::Union => {
                let r = out.pop().expect("rewrite ppr: union right");
                let l = out.pop().expect("rewrite ppr: union left");
                out.push(PhysicalOp::Union(Box::new(l), Box::new(r)));
            }
            RWork::Minus { graph } => {
                let r = out.pop().expect("rewrite ppr: minus right");
                let l = out.pop().expect("rewrite ppr: minus left");
                out.push(PhysicalOp::Minus {
                    left: Box::new(l),
                    right: Box::new(r),
                    graph,
                });
            }
            RWork::SemiJoin { keys, graph, anti } => {
                let r = out.pop().expect("rewrite ppr: semijoin right");
                let l = out.pop().expect("rewrite ppr: semijoin left");
                out.push(wrap_semi_join(l, r, keys, graph, anti));
            }
            RWork::LeftJoin { expr, graph } => {
                let r = out.pop().expect("rewrite ppr: leftjoin right");
                let l = out.pop().expect("rewrite ppr: leftjoin left");
                out.push(PhysicalOp::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr,
                    graph,
                });
            }
            RWork::Group {
                group_vars,
                aggregations,
            } => {
                let i = out.pop().expect("rewrite ppr: group input");
                out.push(PhysicalOp::Group {
                    input: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
            RWork::Project { projection } => {
                let i = out.pop().expect("rewrite ppr: project input");
                out.push(PhysicalOp::Project {
                    input: Box::new(i),
                    projection,
                });
            }
            RWork::Distinct => {
                let i = out.pop().expect("rewrite ppr: distinct inner");
                out.push(PhysicalOp::Distinct(Box::new(i)));
            }
            RWork::Reduced => {
                let i = out.pop().expect("rewrite ppr: reduced inner");
                out.push(PhysicalOp::Reduced(Box::new(i)));
            }
            RWork::OrderBy { conditions } => {
                let i = out.pop().expect("rewrite ppr: orderby input");
                out.push(PhysicalOp::OrderBy {
                    input: Box::new(i),
                    conditions,
                });
            }
            RWork::Slice { start, length } => {
                let i = out.pop().expect("rewrite ppr: slice input");
                out.push(PhysicalOp::Slice {
                    input: Box::new(i),
                    start,
                    length,
                });
            }
            RWork::Service { silent, endpoint } => {
                let i = out.pop().expect("rewrite ppr: service input");
                out.push(PhysicalOp::Service {
                    silent,
                    endpoint,
                    inner: Box::new(i),
                });
            }
            RWork::BackfillGraphVar { var, hidden } => {
                let i = out.pop().expect("rewrite ppr: backfill input");
                out.push(PhysicalOp::BackfillGraphVar {
                    input: Box::new(i),
                    var,
                    hidden,
                });
            }
            RWork::ScorePipe {
                node_var,
                model,
                graph,
            } => {
                let i = out.pop().expect("rewrite ppr: score pipe input");
                out.push(PhysicalOp::ScorePipe {
                    input: Box::new(i),
                    node_var,
                    model,
                    graph,
                });
            }
            RWork::PprPipe {
                node_var,
                seed_var,
                damping,
                preds,
                graph,
            } => {
                let i = out.pop().expect("rewrite ppr: ppr pipe input");
                out.push(PhysicalOp::PprPipe {
                    input: Box::new(i),
                    node_var,
                    seed_var,
                    damping,
                    preds,
                    graph,
                });
            }
            RWork::ForEachGraph { graph } => {
                let i = out.pop().expect("rewrite ppr: for_each_graph inner");
                out.push(PhysicalOp::ForEachGraph {
                    graph,
                    inner: Box::new(i),
                });
            }
        }
    }
    out.pop().expect("rewrite ppr: final result")
}

/// 表达式引用变量收集（批 AZ）：Exists/NotExists 的 pattern 内变量不进
///（含 EXISTS 的表达式整体排除下推，此处不深收集）
fn expr_free_vars(e: &Expr, out: &mut std::collections::HashSet<String>) {
    let mut stack = vec![e];
    while let Some(x) = stack.pop() {
        match x {
            Expr::Variable(v) => {
                out.insert(v.0.clone());
            }
            Expr::Term(_) => {}
            Expr::Not(a) => stack.push(a),
            Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Eq(a, b)
            | Expr::Ne(a, b)
            | Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b) => {
                stack.push(a);
                stack.push(b);
            }
            Expr::FunctionCall { args, .. } => stack.extend(args),
            Expr::Exists(_) | Expr::NotExists(_) => {}
        }
    }
}

/// 表达式含 EXISTS/NOT EXISTS 判定（批 AZ）：下推保守排除（每行求值预算
/// 计数随求值位置行数变化 + 活动图语义隔离——active_graph 唯一消费点是
/// exists_match，排除后 Filter 的 graph 字段无求值面消费，下推安全）
pub(crate) fn expr_has_exists(e: &Expr) -> bool {
    let mut stack = vec![e];
    while let Some(x) = stack.pop() {
        match x {
            Expr::Exists(_) | Expr::NotExists(_) => return true,
            Expr::Not(a) => stack.push(a),
            Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Eq(a, b)
            | Expr::Ne(a, b)
            | Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b) => {
                stack.push(a);
                stack.push(b);
            }
            Expr::FunctionCall { args, .. } => stack.extend(args),
            Expr::Variable(_) | Expr::Term(_) => {}
        }
    }
    false
}

/// 物理算子产出变量收集（批 AZ）：`ok=false` = 投影/聚合语义边界不可判定
///（Project/Group——`SELECT *` 隐式暴露集合不可静态枚举）→ 调用方不下推。
/// Union/LeftJoin 取并集（保守放大产出面 → 下推条件更严不破坏正确性）；
/// Minus 结果 = 左行减法（产出 = 左）；属性函数算子产出 = {node_var,
/// rena_score}（精确——Filter 引用 ?rena_score 下推进算子侧 = 打分行上
/// 过滤，正确且有益）
/// 批 CE-A1：pub(crate) 化——SERVICE VALUES 下推的 inner 产出变量枚举消费点
///（exec/service.rs pushdown_values；Project/Group 边界 ok=false 保守放弃）
pub(crate) fn phys_produce_vars(
    op: &PhysicalOp,
    out: &mut std::collections::HashSet<String>,
    ok: &mut bool,
) {
    // 批 AZ 热修：显式栈迭代（深 BIND/Join 脊柱递归面——can_push 判据对深
    // 子树的全量遍历不再依赖调用栈；集合累积序无语义）
    let mut stack: Vec<&PhysicalOp> = vec![op];
    while let Some(o) = stack.pop() {
        match o {
            PhysicalOp::IndexScan { pattern, .. } | PhysicalOp::IndexRangeScan { pattern, .. } => {
                if let crate::ast::TermPat::Var(v) = &pattern.s {
                    out.insert(v.clone());
                }
                if let crate::ast::TermPat::Var(v) = &pattern.o {
                    out.insert(v.clone());
                }
                // 变量谓语经 parser 的 PathExpr::Iri("?v") 占位编码（剥离前导 `?` 对齐 Bindings 键）
                if let crate::ast::PredicatePat::Path(crate::ast::PathExpr::Iri(v)) = &pattern.p {
                    if let Some(pvar) = v.strip_prefix('?') {
                        out.insert(pvar.to_string());
                    }
                }
            }
            PhysicalOp::PathScan {
                subject, object, ..
            } => {
                if let crate::ast::TermPat::Var(v) = subject {
                    out.insert(v.clone());
                }
                if let crate::ast::TermPat::Var(v) = object {
                    out.insert(v.clone());
                }
            }
            PhysicalOp::Values { vars, .. } => {
                for v in vars {
                    out.insert(v.0.clone());
                }
            }
            PhysicalOp::Join { left, right, .. } | PhysicalOp::Union(left, right) => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::LeftJoin { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::Minus { left, .. }
            | PhysicalOp::SemiJoin { left, .. }
            | PhysicalOp::AntiJoin { left, .. } => stack.push(left),
            PhysicalOp::Filter { input, .. } => stack.push(input),
            PhysicalOp::Extend { input, var, .. } => {
                out.insert(var.0.clone());
                stack.push(input);
            }
            PhysicalOp::BackfillGraphVar { input, var, .. } => {
                out.insert(var.0.clone());
                stack.push(input);
            }
            PhysicalOp::Distinct(inner)
            | PhysicalOp::Reduced(inner)
            | PhysicalOp::OrderBy { input: inner, .. }
            | PhysicalOp::Slice { input: inner, .. }
            | PhysicalOp::Service { inner, .. } => stack.push(inner),
            PhysicalOp::KnnScan { node_var, .. }
            | PhysicalOp::KnnAnnScan { node_var, .. }
            | PhysicalOp::PprScan { node_var, .. }
            | PhysicalOp::PprPipe { node_var, .. }
            | PhysicalOp::ScoreScan { node_var, .. }
            | PhysicalOp::ScorePipe { node_var, .. }
            | PhysicalOp::BestCandidateScan { node_var, .. } => {
                out.insert(node_var.clone());
                out.insert(RENA_KNN_SCORE_VAR.to_string());
            }
            PhysicalOp::GraphNames { graph } => {
                if let Some(var) = graph_binding_var(graph) {
                    out.insert(var.0.clone());
                }
            }
            PhysicalOp::ForEachGraph { graph, inner } => {
                if let GraphName::Variable(var) = graph {
                    out.insert(var.0.clone());
                }
                stack.push(inner);
            }
            PhysicalOp::Empty => {}
            // 批 CE-A1：Leapfrog 产出 = 环上变量序（环核原子变量全在其中——
            // 悬垂原子由 plan_bgp 折叠回二元链，不进算子）
            PhysicalOp::Leapfrog { var_order, .. } => {
                for v in var_order {
                    out.insert(v.0.clone());
                }
            }
            // 投影/聚合语义边界：产出集合经投影裁剪不可静态枚举——保守不可判定
            PhysicalOp::Project { .. } | PhysicalOp::Group { .. } => {
                *ok = false;
            }
        }
    }
}

/// Issue `#151` (`V5-B03`): 判定表达式静态结构是否可能抛出查询级静态错误（`EXISTS`/`NotExists`
/// 含预算/墙钟/内部未注册函数，或未知扩展函数调用 `UnknownFunction`）。简单值错由算子回落处理。
pub(crate) fn expr_may_raise_static_error(e: &Expr) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return true,
            Expr::FunctionCall { iri, args } => {
                if !is_known_builtin(&iri.0) {
                    return true;
                }
                stack.extend(args);
            }
            Expr::Not(a) => stack.push(a),
            Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Eq(a, b)
            | Expr::Ne(a, b)
            | Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b) => {
                stack.push(a);
                stack.push(b);
            }
            Expr::Variable(_) | Expr::Term(_) => {}
        }
    }
    false
}

pub(crate) fn agg_may_raise_static_error(agg: &AggExpr) -> bool {
    match agg {
        AggExpr::Count { expr: None, .. } => false,
        AggExpr::Count { expr: Some(e), .. }
        | AggExpr::Sum { expr: e, .. }
        | AggExpr::Min { expr: e, .. }
        | AggExpr::Max { expr: e, .. }
        | AggExpr::Avg { expr: e, .. }
        | AggExpr::GroupConcat { expr: e, .. }
        | AggExpr::Sample { expr: e, .. } => expr_may_raise_static_error(e),
    }
}

/// Issue `#151` (`V5-B03`): 判定物理算子子树是否可能在无行/少行消费下触发查询级静态错误：
/// - `Service`/`ScoreScan`/`ScorePipe`/`PprPipe`/`PathScan` 及表达式/聚合中的静态错误；
/// - 运行期开启 `QueryMemoryLease` 时，`Distinct`/`OrderBy`/`Group`/`Values` 仍需执行以传播
///   `GlobalMemoryExhausted`（计划期 `current_memory_lease() == None`，不阻断正常 `Filter` 下推）。
pub(crate) fn op_may_raise_query_error(op: &PhysicalOp) -> bool {
    let track_mem = crate::exec::guard::current_memory_lease().is_some();
    let mut stack = vec![op];
    while let Some(cur) = stack.pop() {
        match cur {
            PhysicalOp::Service { .. }
            | PhysicalOp::ScoreScan { .. }
            | PhysicalOp::ScorePipe { .. }
            | PhysicalOp::PprPipe { .. }
            | PhysicalOp::PathScan { .. } => return true,
            PhysicalOp::Filter { input, expr, .. } | PhysicalOp::Extend { input, expr, .. } => {
                if expr_may_raise_static_error(expr) {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::LeftJoin {
                left, right, expr, ..
            } => {
                if expr.as_ref().is_some_and(expr_may_raise_static_error) {
                    return true;
                }
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::Join { left, right, .. }
            | PhysicalOp::Union(left, right)
            | PhysicalOp::Minus { left, right, .. }
            | PhysicalOp::SemiJoin { left, right, .. }
            | PhysicalOp::AntiJoin { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::Group {
                input,
                aggregations,
                ..
            } => {
                if track_mem
                    || aggregations
                        .iter()
                        .any(|(_, agg)| agg_may_raise_static_error(agg))
                {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::OrderBy { input, conditions } => {
                if track_mem
                    || conditions
                        .iter()
                        .any(|(e, _)| expr_may_raise_static_error(e))
                {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::Distinct(input) => {
                if track_mem {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::Values { .. } => {
                if track_mem {
                    return true;
                }
            }
            PhysicalOp::Project { input, .. }
            | PhysicalOp::Reduced(input)
            | PhysicalOp::Slice { input, .. }
            | PhysicalOp::BackfillGraphVar { input, .. }
            | PhysicalOp::ForEachGraph { inner: input, .. } => stack.push(input),
            PhysicalOp::IndexRangeScan { residual, .. } => {
                if residual.as_ref().is_some_and(expr_may_raise_static_error) {
                    return true;
                }
            }
            PhysicalOp::IndexScan { .. }
            | PhysicalOp::KnnScan { .. }
            | PhysicalOp::KnnAnnScan { .. }
            | PhysicalOp::PprScan { .. }
            | PhysicalOp::BestCandidateScan { .. }
            | PhysicalOp::Leapfrog { .. }
            | PhysicalOp::GraphNames { .. }
            | PhysicalOp::Empty => {}
        }
    }
    false
}

/// Issue `#151` (`V5-B03`): 收集物理算子树必定绑定的变量集合（`Group` 严格取 `group_vars ∩ guaranteed(input)`，
/// 避免将 `VALUES UNDEF GROUP BY ?g` 的未绑定分组键或可空聚合误标为必绑）。
#[allow(dead_code)]
pub(crate) fn phys_guaranteed_bound_vars(op: &PhysicalOp) -> HashSet<String> {
    enum PBoundWork<'a> {
        Down(&'a PhysicalOp),
        Union2,
        Intersect2,
        AddStr(String),
        Backfill {
            var: &'a Variable,
            hidden: &'a Variable,
        },
        RestrictVars(&'a [Variable]),
    }

    let mut work = vec![PBoundWork::Down(op)];
    let mut res: Vec<HashSet<String>> = Vec::new();
    while let Some(item) = work.pop() {
        match item {
            PBoundWork::Down(node) => match node {
                PhysicalOp::IndexScan { pattern, .. }
                | PhysicalOp::IndexRangeScan { pattern, .. } => {
                    let mut set = HashSet::new();
                    if let TermPat::Var(v) = &pattern.s {
                        set.insert(v.clone());
                    }
                    if let TermPat::Var(v) = &pattern.o {
                        set.insert(v.clone());
                    }
                    if let PredicatePat::Path(PathExpr::Iri(v)) = &pattern.p {
                        if let Some(pvar) = v.strip_prefix('?') {
                            set.insert(pvar.to_string());
                        }
                    }
                    res.push(set);
                }
                PhysicalOp::PathScan {
                    subject, object, ..
                } => {
                    let mut set = HashSet::new();
                    if let TermPat::Var(v) = subject {
                        set.insert(v.clone());
                    }
                    if let TermPat::Var(v) = object {
                        set.insert(v.clone());
                    }
                    res.push(set);
                }
                PhysicalOp::Values { vars, rows } => {
                    let mut set = HashSet::new();
                    if !rows.is_empty() {
                        for (i, v) in vars.iter().enumerate() {
                            if rows
                                .iter()
                                .all(|row| row.get(i).and_then(|o| o.as_ref()).is_some())
                            {
                                set.insert(v.0.clone());
                            }
                        }
                    }
                    res.push(set);
                }
                PhysicalOp::Join { left, right, .. } => {
                    work.push(PBoundWork::Union2);
                    work.push(PBoundWork::Down(right));
                    work.push(PBoundWork::Down(left));
                }
                PhysicalOp::Union(l, r) => {
                    work.push(PBoundWork::Intersect2);
                    work.push(PBoundWork::Down(r));
                    work.push(PBoundWork::Down(l));
                }
                PhysicalOp::LeftJoin { left, .. }
                | PhysicalOp::Minus { left, .. }
                | PhysicalOp::SemiJoin { left, .. }
                | PhysicalOp::AntiJoin { left, .. } => {
                    work.push(PBoundWork::Down(left));
                }
                PhysicalOp::Filter { input, .. }
                | PhysicalOp::Extend { input, .. }
                | PhysicalOp::Distinct(input)
                | PhysicalOp::Reduced(input)
                | PhysicalOp::OrderBy { input, .. }
                | PhysicalOp::Slice { input, .. } => {
                    work.push(PBoundWork::Down(input));
                }
                PhysicalOp::BackfillGraphVar { input, var, hidden } => {
                    work.push(PBoundWork::Backfill { var, hidden });
                    work.push(PBoundWork::Down(input));
                }
                PhysicalOp::ForEachGraph { graph, inner } => {
                    if let GraphName::Variable(v) = graph {
                        work.push(PBoundWork::AddStr(v.0.clone()));
                    }
                    work.push(PBoundWork::Down(inner));
                }
                PhysicalOp::Project { input, projection } => {
                    if !projection.iter().any(|v| v.0 == "*") {
                        work.push(PBoundWork::RestrictVars(projection));
                    }
                    work.push(PBoundWork::Down(input));
                }
                PhysicalOp::Group {
                    input, group_vars, ..
                } => {
                    work.push(PBoundWork::RestrictVars(group_vars));
                    work.push(PBoundWork::Down(input));
                }
                PhysicalOp::KnnScan { node_var, .. }
                | PhysicalOp::KnnAnnScan { node_var, .. }
                | PhysicalOp::BestCandidateScan { node_var, .. }
                | PhysicalOp::ScoreScan { node_var, .. } => {
                    let mut set = HashSet::new();
                    set.insert(node_var.clone());
                    res.push(set);
                }
                PhysicalOp::PprScan {
                    node_var, seed_var, ..
                } => {
                    let mut set = HashSet::new();
                    if seed_var.is_none() {
                        set.insert(node_var.clone());
                    }
                    res.push(set);
                }
                PhysicalOp::PprPipe {
                    input, node_var, ..
                }
                | PhysicalOp::ScorePipe {
                    input, node_var, ..
                } => {
                    work.push(PBoundWork::AddStr(node_var.clone()));
                    work.push(PBoundWork::Down(input));
                }
                PhysicalOp::Leapfrog { var_order, .. } => {
                    res.push(var_order.iter().map(|v| v.0.clone()).collect());
                }
                PhysicalOp::GraphNames { graph } => {
                    let mut set = HashSet::new();
                    if let Some(v) = graph_binding_var(graph) {
                        set.insert(v.0.clone());
                    }
                    res.push(set);
                }
                PhysicalOp::Service { .. } | PhysicalOp::Empty => {
                    res.push(HashSet::new());
                }
            },
            PBoundWork::Union2 => {
                let b = res.pop().unwrap_or_default();
                let mut a = res.pop().unwrap_or_default();
                a.extend(b);
                res.push(a);
            }
            PBoundWork::Intersect2 => {
                let b = res.pop().unwrap_or_default();
                let mut a = res.pop().unwrap_or_default();
                a.retain(|k| b.contains(k));
                res.push(a);
            }
            PBoundWork::AddStr(v) => {
                if let Some(top) = res.last_mut() {
                    top.insert(v);
                }
            }
            PBoundWork::Backfill { var, hidden } => {
                if let Some(top) = res.last_mut() {
                    top.remove(&hidden.0);
                    top.insert(var.0.clone());
                }
            }
            PBoundWork::RestrictVars(vars) => {
                let keep: HashSet<&str> = vars.iter().map(|v| v.0.as_str()).collect();
                if let Some(top) = res.last_mut() {
                    top.retain(|k| keep.contains(k.as_str()));
                }
            }
        }
    }
    res.pop().unwrap_or_default()
}

/// #143：迭代收集物理算子树对外可产出的变量名（含剥离前导 `?` 的变量谓语、
/// `Project` 投影集合及 `Group` 分组/聚合变量；用于 `plan_join` 与连接分桶）。
pub(crate) fn op_output_vars(op: &PhysicalOp) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack: Vec<&PhysicalOp> = vec![op];
    while let Some(o) = stack.pop() {
        match o {
            PhysicalOp::IndexScan { pattern, .. } | PhysicalOp::IndexRangeScan { pattern, .. } => {
                if let crate::ast::TermPat::Var(v) = &pattern.s {
                    out.insert(v.clone());
                }
                if let crate::ast::TermPat::Var(v) = &pattern.o {
                    out.insert(v.clone());
                }
                if let crate::ast::PredicatePat::Path(crate::ast::PathExpr::Iri(v)) = &pattern.p {
                    if let Some(pvar) = v.strip_prefix('?') {
                        out.insert(pvar.to_string());
                    }
                }
            }
            PhysicalOp::PathScan {
                subject, object, ..
            } => {
                if let crate::ast::TermPat::Var(v) = subject {
                    out.insert(v.clone());
                }
                if let crate::ast::TermPat::Var(v) = object {
                    out.insert(v.clone());
                }
            }
            PhysicalOp::Values { vars, .. } => {
                for v in vars {
                    out.insert(v.0.clone());
                }
            }
            PhysicalOp::Join { left, right, .. }
            | PhysicalOp::Union(left, right)
            | PhysicalOp::LeftJoin { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::Minus { left, .. }
            | PhysicalOp::SemiJoin { left, .. }
            | PhysicalOp::AntiJoin { left, .. }
            | PhysicalOp::Filter { input: left, .. }
            | PhysicalOp::Distinct(left)
            | PhysicalOp::Reduced(left)
            | PhysicalOp::OrderBy { input: left, .. }
            | PhysicalOp::Slice { input: left, .. }
            | PhysicalOp::Service { inner: left, .. } => stack.push(left),
            PhysicalOp::Extend { input, var, .. }
            | PhysicalOp::BackfillGraphVar { input, var, .. } => {
                out.insert(var.0.clone());
                stack.push(input);
            }
            PhysicalOp::Project { input, projection } => {
                if projection.iter().any(|v| v.0 == "*") {
                    stack.push(input);
                } else {
                    for v in projection {
                        out.insert(v.0.clone());
                    }
                }
            }
            PhysicalOp::Group {
                group_vars,
                aggregations,
                ..
            } => {
                for v in group_vars {
                    out.insert(v.0.clone());
                }
                for (v, _) in aggregations {
                    out.insert(v.0.clone());
                }
            }
            PhysicalOp::KnnScan { node_var, .. }
            | PhysicalOp::KnnAnnScan { node_var, .. }
            | PhysicalOp::PprScan { node_var, .. }
            | PhysicalOp::ScoreScan { node_var, .. }
            | PhysicalOp::BestCandidateScan { node_var, .. } => {
                out.insert(node_var.clone());
                out.insert(RENA_KNN_SCORE_VAR.to_string());
            }
            PhysicalOp::PprPipe {
                input, node_var, ..
            }
            | PhysicalOp::ScorePipe {
                input, node_var, ..
            } => {
                out.insert(node_var.clone());
                out.insert(RENA_KNN_SCORE_VAR.to_string());
                stack.push(input);
            }
            PhysicalOp::GraphNames { graph } => {
                if let Some(var) = graph_binding_var(graph) {
                    out.insert(var.0.clone());
                }
            }
            PhysicalOp::ForEachGraph { graph, inner } => {
                if let GraphName::Variable(var) = graph {
                    out.insert(var.0.clone());
                }
                stack.push(inner);
            }
            PhysicalOp::Leapfrog { var_order, .. } => {
                for v in var_order {
                    out.insert(v.0.clone());
                }
            }
            PhysicalOp::Empty => {}
        }
    }
    out
}

/// 批 AZ（ADR-AZ3 配套）：FILTER 下推 Join 左——表达式引用变量 ⊆ 左子树
/// 产出变量且不含 EXISTS 时下推（join 前过滤 = join 后过滤等价：下推条件
/// 保证 F 引用变量全由左产出，右侧同名变量经 join 等值合并后取值不变）；
/// 下推后递归续推（左子树自身为 Join 链时继续下沉）。**PhysicalOp 层单源**
///（代数层 Bgp 是整体节点，BGP 内部 Join 链是 plan_bgp 折叠产物——只有
/// 物理层可见；代数层 push_filters 维持 v1 包裹整理）。价值面：ScorePipe
/// 的 input 吃到过滤后候选——`BGP 兄弟 + FILTER + rena:score` 形态打分数
/// 从 N 降到 c′（符号先行：过滤在前、打分殿后）。接线 = execute_algebra_full
/// plan 后、rewrite_score_joins 前
type StackedFilterList = Vec<(Expr, GraphName)>;

fn split_pushable_filters(
    filters: StackedFilterList,
    left: &PhysicalOp,
    right: &PhysicalOp,
    parent_cond: Option<&Expr>,
    require_right_disjoint: bool,
) -> (StackedFilterList, StackedFilterList) {
    let mut blocked = false;
    let mut kept = Vec::new();
    let mut pushed_left = Vec::new();
    for (expr, graph) in filters.into_iter().rev() {
        let safe =
            !blocked && filter_push_safe(left, right, parent_cond, &expr, require_right_disjoint);
        if safe {
            pushed_left.push((expr, graph));
        } else {
            if !crate::optimize::rewrite::analysis::expr_is_pure_deterministic(&expr)
                || expr_may_raise_static_error(&expr)
            {
                blocked = true;
            }
            kept.push((expr, graph));
        }
    }
    (kept, pushed_left)
}

pub fn rewrite_push_filters(op: PhysicalOp) -> PhysicalOp {
    // 批 AZ 热修：工作栈复刻原递归序（defunctionalization——与
    // rewrite_score_joins 同构）。Filter 下推分支逐字复刻：can_push 时把
    // Filter{left} 作为新 Down 压栈（复刻原递归续推——其 input 若仍为 Join
    // 则下一轮继续下沉）；右支随后压栈（原递归左先右后求值序）。深
    // BIND/Join/Minus 脊柱不再依赖调用栈——批 AZ 递归回归根治
    #[allow(clippy::large_enum_variant)]
    enum PWork {
        Down(PhysicalOp),
        Filter {
            expr: Expr,
            graph: GraphName,
        },
        Extend {
            var: Variable,
            expr: Expr,
            graph: GraphName,
        },
        Join {
            algorithm: join::JoinAlgorithm,
        },
        Union,
        Minus {
            graph: GraphName,
        },
        SemiJoin {
            keys: Vec<Variable>,
            graph: GraphName,
            anti: bool,
        },
        LeftJoin {
            expr: Option<Expr>,
            graph: GraphName,
        },
        Group {
            group_vars: Vec<Variable>,
            aggregations: Vec<(Variable, AggExpr)>,
        },
        Project {
            projection: Vec<Variable>,
        },
        Distinct,
        Reduced,
        OrderBy {
            conditions: Vec<(Expr, bool)>,
        },
        Slice {
            start: usize,
            length: Option<usize>,
        },
        Service {
            silent: bool,
            endpoint: TermPat,
        },
        BackfillGraphVar {
            var: Variable,
            hidden: Variable,
        },
        ScorePipe {
            node_var: String,
            model: String,
            graph: GraphName,
        },
        PprPipe {
            node_var: String,
            seed_var: String,
            damping: f64,
            preds: Option<Vec<String>>,
            graph: GraphName,
        },
        ForEachGraph {
            graph: GraphName,
        },
    }
    let mut stack: Vec<PWork> = vec![PWork::Down(op)];
    let mut out: Vec<PhysicalOp> = Vec::new();
    while let Some(w) = stack.pop() {
        match w {
            PWork::Down(op) => {
                if matches!(op, PhysicalOp::Filter { .. }) {
                    let mut cur = op;
                    let mut filters: Vec<(Expr, GraphName)> = Vec::new();
                    while let PhysicalOp::Filter { input, expr, graph } = cur {
                        filters.push((expr, graph));
                        cur = *input;
                    }
                    let wrap_left = |mut left_op: PhysicalOp, pushed: Vec<(Expr, GraphName)>| {
                        for (expr, graph) in pushed {
                            left_op = PhysicalOp::Filter {
                                input: Box::new(left_op),
                                expr,
                                graph,
                            };
                        }
                        left_op
                    };
                    match cur {
                        PhysicalOp::Join {
                            left,
                            right,
                            algorithm,
                        } => {
                            let (kept, pushed) =
                                split_pushable_filters(filters, &left, &right, None, false);
                            for (expr, graph) in kept.into_iter().rev() {
                                stack.push(PWork::Filter { expr, graph });
                            }
                            stack.push(PWork::Join { algorithm });
                            stack.push(PWork::Down(*right));
                            stack.push(PWork::Down(wrap_left(*left, pushed)));
                        }
                        PhysicalOp::LeftJoin {
                            left,
                            right,
                            expr: lj_expr,
                            graph: lj_graph,
                        } => {
                            let (kept, pushed) = split_pushable_filters(
                                filters,
                                &left,
                                &right,
                                lj_expr.as_ref(),
                                true,
                            );
                            for (expr, graph) in kept.into_iter().rev() {
                                stack.push(PWork::Filter { expr, graph });
                            }
                            stack.push(PWork::LeftJoin {
                                expr: lj_expr,
                                graph: lj_graph,
                            });
                            stack.push(PWork::Down(*right));
                            stack.push(PWork::Down(wrap_left(*left, pushed)));
                        }
                        other => {
                            for (expr, graph) in filters {
                                stack.push(PWork::Filter { expr, graph });
                            }
                            stack.push(PWork::Down(other));
                        }
                    }
                    continue;
                }
                match op {
                    PhysicalOp::Join {
                        left,
                        right,
                        algorithm,
                    } => {
                        stack.push(PWork::Join { algorithm });
                        stack.push(PWork::Down(*right));
                        stack.push(PWork::Down(*left));
                    }
                    PhysicalOp::Extend {
                        input,
                        var,
                        expr,
                        graph,
                    } => {
                        stack.push(PWork::Extend { var, expr, graph });
                        stack.push(PWork::Down(*input));
                    }
                    PhysicalOp::LeftJoin {
                        left,
                        right,
                        expr,
                        graph,
                    } => {
                        stack.push(PWork::LeftJoin { expr, graph });
                        stack.push(PWork::Down(*right));
                        stack.push(PWork::Down(*left));
                    }
                    PhysicalOp::Minus { left, right, graph } => {
                        stack.push(PWork::Minus { graph });
                        stack.push(PWork::Down(*right));
                        stack.push(PWork::Down(*left));
                    }
                    PhysicalOp::SemiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        stack.push(PWork::SemiJoin {
                            keys,
                            graph,
                            anti: false,
                        });
                        stack.push(PWork::Down(*right));
                        stack.push(PWork::Down(*left));
                    }
                    PhysicalOp::AntiJoin {
                        left,
                        right,
                        keys,
                        graph,
                    } => {
                        stack.push(PWork::SemiJoin {
                            keys,
                            graph,
                            anti: true,
                        });
                        stack.push(PWork::Down(*right));
                        stack.push(PWork::Down(*left));
                    }
                    PhysicalOp::Union(l, r) => {
                        stack.push(PWork::Union);
                        stack.push(PWork::Down(*r));
                        stack.push(PWork::Down(*l));
                    }
                    PhysicalOp::Group {
                        input,
                        group_vars,
                        aggregations,
                    } => {
                        stack.push(PWork::Group {
                            group_vars,
                            aggregations,
                        });
                        stack.push(PWork::Down(*input));
                    }
                    PhysicalOp::Project { input, projection } => {
                        stack.push(PWork::Project { projection });
                        stack.push(PWork::Down(*input));
                    }
                    PhysicalOp::Distinct(inner) => {
                        stack.push(PWork::Distinct);
                        stack.push(PWork::Down(*inner));
                    }
                    PhysicalOp::Reduced(inner) => {
                        stack.push(PWork::Reduced);
                        stack.push(PWork::Down(*inner));
                    }
                    PhysicalOp::OrderBy { input, conditions } => {
                        stack.push(PWork::OrderBy { conditions });
                        stack.push(PWork::Down(*input));
                    }
                    PhysicalOp::Slice {
                        input,
                        start,
                        length,
                    } => {
                        stack.push(PWork::Slice { start, length });
                        stack.push(PWork::Down(*input));
                    }
                    PhysicalOp::Service {
                        silent,
                        endpoint,
                        inner,
                    } => {
                        stack.push(PWork::Service { silent, endpoint });
                        stack.push(PWork::Down(*inner));
                    }
                    PhysicalOp::BackfillGraphVar { input, var, hidden } => {
                        stack.push(PWork::BackfillGraphVar { var, hidden });
                        stack.push(PWork::Down(*input));
                    }
                    PhysicalOp::ForEachGraph { graph, inner } => {
                        stack.push(PWork::ForEachGraph { graph });
                        stack.push(PWork::Down(*inner));
                    }
                    PhysicalOp::ScorePipe {
                        input,
                        node_var,
                        model,
                        graph,
                    } => {
                        stack.push(PWork::ScorePipe {
                            node_var,
                            model,
                            graph,
                        });
                        stack.push(PWork::Down(*input));
                    }
                    PhysicalOp::PprPipe {
                        input,
                        node_var,
                        seed_var,
                        damping,
                        preds,
                        graph,
                    } => {
                        stack.push(PWork::PprPipe {
                            node_var,
                            seed_var,
                            damping,
                            preds,
                            graph,
                        });
                        stack.push(PWork::Down(*input));
                    }
                    // 真叶原样
                    leaf => out.push(leaf),
                }
            }
            PWork::Filter { expr, graph } => {
                let i = out.pop().expect("push filters: filter input");
                out.push(PhysicalOp::Filter {
                    input: Box::new(i),
                    expr,
                    graph,
                });
            }
            PWork::Extend { var, expr, graph } => {
                let i = out.pop().expect("push filters: extend input");
                out.push(PhysicalOp::Extend {
                    input: Box::new(i),
                    var,
                    expr,
                    graph,
                });
            }
            PWork::Join { algorithm } => {
                let r = out.pop().expect("push filters: join right");
                let l = out.pop().expect("push filters: join left");
                out.push(PhysicalOp::Join {
                    left: Box::new(l),
                    right: Box::new(r),
                    algorithm,
                });
            }
            PWork::Union => {
                let r = out.pop().expect("push filters: union right");
                let l = out.pop().expect("push filters: union left");
                out.push(PhysicalOp::Union(Box::new(l), Box::new(r)));
            }
            PWork::Minus { graph } => {
                let r = out.pop().expect("push filters: minus right");
                let l = out.pop().expect("push filters: minus left");
                out.push(PhysicalOp::Minus {
                    left: Box::new(l),
                    right: Box::new(r),
                    graph,
                });
            }
            PWork::SemiJoin { keys, graph, anti } => {
                let r = out.pop().expect("push filters: semijoin right");
                let l = out.pop().expect("push filters: semijoin left");
                out.push(wrap_semi_join(l, r, keys, graph, anti));
            }
            PWork::LeftJoin { expr, graph } => {
                let r = out.pop().expect("push filters: leftjoin right");
                let l = out.pop().expect("push filters: leftjoin left");
                out.push(PhysicalOp::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr,
                    graph,
                });
            }
            PWork::Group {
                group_vars,
                aggregations,
            } => {
                let i = out.pop().expect("push filters: group input");
                out.push(PhysicalOp::Group {
                    input: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
            PWork::Project { projection } => {
                let i = out.pop().expect("push filters: project input");
                out.push(PhysicalOp::Project {
                    input: Box::new(i),
                    projection,
                });
            }
            PWork::Distinct => {
                let i = out.pop().expect("push filters: distinct input");
                out.push(PhysicalOp::Distinct(Box::new(i)));
            }
            PWork::Reduced => {
                let i = out.pop().expect("push filters: reduced input");
                out.push(PhysicalOp::Reduced(Box::new(i)));
            }
            PWork::OrderBy { conditions } => {
                let i = out.pop().expect("push filters: orderby input");
                out.push(PhysicalOp::OrderBy {
                    input: Box::new(i),
                    conditions,
                });
            }
            PWork::Slice { start, length } => {
                let i = out.pop().expect("push filters: slice input");
                out.push(PhysicalOp::Slice {
                    input: Box::new(i),
                    start,
                    length,
                });
            }
            PWork::Service { silent, endpoint } => {
                let i = out.pop().expect("push filters: service input");
                out.push(PhysicalOp::Service {
                    silent,
                    endpoint,
                    inner: Box::new(i),
                });
            }
            PWork::BackfillGraphVar { var, hidden } => {
                let i = out.pop().expect("push filters: backfill input");
                out.push(PhysicalOp::BackfillGraphVar {
                    input: Box::new(i),
                    var,
                    hidden,
                });
            }
            PWork::ScorePipe {
                node_var,
                model,
                graph,
            } => {
                let i = out.pop().expect("push filters: pipe input");
                out.push(PhysicalOp::ScorePipe {
                    input: Box::new(i),
                    node_var,
                    model,
                    graph,
                });
            }
            PWork::PprPipe {
                node_var,
                seed_var,
                damping,
                preds,
                graph,
            } => {
                let i = out.pop().expect("push filters: ppr pipe input");
                out.push(PhysicalOp::PprPipe {
                    input: Box::new(i),
                    node_var,
                    seed_var,
                    damping,
                    preds,
                    graph,
                });
            }
            PWork::ForEachGraph { graph } => {
                let i = out.pop().expect("push filters: for_each_graph inner");
                out.push(PhysicalOp::ForEachGraph {
                    graph,
                    inner: Box::new(i),
                });
            }
        }
    }
    out.pop().expect("push filters: final result")
}

/// 批 AZ 热修：FILTER 下推判据（原 Filter 臂内联逻辑抽出单源——变量归属
/// ⊆ 左产出 + 无 EXISTS 双条件）
fn filter_pushable(left: &PhysicalOp, expr: &Expr) -> bool {
    if expr_has_exists(expr) {
        return false;
    }
    let mut vars = std::collections::HashSet::new();
    let mut ok = true;
    phys_produce_vars(left, &mut vars, &mut ok);
    let mut fv = std::collections::HashSet::new();
    expr_free_vars(expr, &mut fv);
    ok && fv.iter().all(|v| vars.contains(v))
}

fn filter_push_safe(
    left: &PhysicalOp,
    right: &PhysicalOp,
    parent_cond: Option<&Expr>,
    expr: &Expr,
    require_right_disjoint: bool,
) -> bool {
    if !crate::optimize::rewrite::analysis::expr_is_pure_deterministic(expr) {
        return false;
    }
    if !filter_pushable(left, expr)
        || expr_may_raise_static_error(expr)
        || op_may_raise_query_error(right)
        || parent_cond.is_some_and(expr_may_raise_static_error)
    {
        return false;
    }
    let mut fv = std::collections::HashSet::new();
    expr_free_vars(expr, &mut fv);
    let right_vars = op_output_vars(right);
    if fv.iter().all(|v| !right_vars.contains(v)) {
        return true;
    }
    if require_right_disjoint {
        return false;
    }
    let left_gb = phys_guaranteed_bound_vars(left);
    fv.iter().all(|v| left_gb.contains(v))
        && crate::optimize::rewrite::analysis::expr_lang_case_insensitive_safe(expr)
}

/// `#151`: 迭代式将落于单谓词 `IndexScan` 上的安全标量范围过滤合取链下推融合为 `PhysicalOp::IndexRangeScan`。
pub fn rewrite_range_scans(op: PhysicalOp) -> PhysicalOp {
    #[allow(clippy::large_enum_variant)]
    enum RngWork {
        Down(PhysicalOp),
        Filter {
            expr: Expr,
            graph: GraphName,
        },
        Extend {
            var: Variable,
            expr: Expr,
            graph: GraphName,
        },
        Join {
            algorithm: join::JoinAlgorithm,
        },
        Union,
        Minus {
            graph: GraphName,
        },
        SemiJoin {
            keys: Vec<Variable>,
            graph: GraphName,
            anti: bool,
        },
        LeftJoin {
            expr: Option<Expr>,
            graph: GraphName,
        },
        Group {
            group_vars: Vec<Variable>,
            aggregations: Vec<(Variable, AggExpr)>,
        },
        Project {
            projection: Vec<Variable>,
        },
        Distinct,
        Reduced,
        OrderBy {
            conditions: Vec<(Expr, bool)>,
        },
        Slice {
            start: usize,
            length: Option<usize>,
        },
        Service {
            silent: bool,
            endpoint: TermPat,
        },
        BackfillGraphVar {
            var: Variable,
            hidden: Variable,
        },
        ScorePipe {
            node_var: String,
            model: String,
            graph: GraphName,
        },
        PprPipe {
            node_var: String,
            seed_var: String,
            damping: f64,
            preds: Option<Vec<String>>,
            graph: GraphName,
        },
        ForEachGraph {
            graph: GraphName,
        },
    }
    let mut stack: Vec<RngWork> = vec![RngWork::Down(op)];
    let mut out: Vec<PhysicalOp> = Vec::new();
    while let Some(w) = stack.pop() {
        match w {
            RngWork::Down(op) => match op {
                PhysicalOp::Filter { input, expr, graph } => {
                    stack.push(RngWork::Filter { expr, graph });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::Join {
                    left,
                    right,
                    algorithm,
                } => {
                    stack.push(RngWork::Join { algorithm });
                    stack.push(RngWork::Down(*right));
                    stack.push(RngWork::Down(*left));
                }
                PhysicalOp::Extend {
                    input,
                    var,
                    expr,
                    graph,
                } => {
                    stack.push(RngWork::Extend { var, expr, graph });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::LeftJoin {
                    left,
                    right,
                    expr,
                    graph,
                } => {
                    stack.push(RngWork::LeftJoin { expr, graph });
                    stack.push(RngWork::Down(*right));
                    stack.push(RngWork::Down(*left));
                }
                PhysicalOp::Minus { left, right, graph } => {
                    stack.push(RngWork::Minus { graph });
                    stack.push(RngWork::Down(*right));
                    stack.push(RngWork::Down(*left));
                }
                PhysicalOp::SemiJoin {
                    left,
                    right,
                    keys,
                    graph,
                } => {
                    stack.push(RngWork::SemiJoin {
                        keys,
                        graph,
                        anti: false,
                    });
                    stack.push(RngWork::Down(*right));
                    stack.push(RngWork::Down(*left));
                }
                PhysicalOp::AntiJoin {
                    left,
                    right,
                    keys,
                    graph,
                } => {
                    stack.push(RngWork::SemiJoin {
                        keys,
                        graph,
                        anti: true,
                    });
                    stack.push(RngWork::Down(*right));
                    stack.push(RngWork::Down(*left));
                }
                PhysicalOp::Union(l, r) => {
                    stack.push(RngWork::Union);
                    stack.push(RngWork::Down(*r));
                    stack.push(RngWork::Down(*l));
                }
                PhysicalOp::Group {
                    input,
                    group_vars,
                    aggregations,
                } => {
                    stack.push(RngWork::Group {
                        group_vars,
                        aggregations,
                    });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::Project { input, projection } => {
                    stack.push(RngWork::Project { projection });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::Distinct(inner) => {
                    stack.push(RngWork::Distinct);
                    stack.push(RngWork::Down(*inner));
                }
                PhysicalOp::Reduced(inner) => {
                    stack.push(RngWork::Reduced);
                    stack.push(RngWork::Down(*inner));
                }
                PhysicalOp::OrderBy { input, conditions } => {
                    stack.push(RngWork::OrderBy { conditions });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::Slice {
                    input,
                    start,
                    length,
                } => {
                    stack.push(RngWork::Slice { start, length });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::Service {
                    silent,
                    endpoint,
                    inner,
                } => {
                    stack.push(RngWork::Service { silent, endpoint });
                    stack.push(RngWork::Down(*inner));
                }
                PhysicalOp::BackfillGraphVar { input, var, hidden } => {
                    stack.push(RngWork::BackfillGraphVar { var, hidden });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::ForEachGraph { graph, inner } => {
                    stack.push(RngWork::ForEachGraph { graph });
                    stack.push(RngWork::Down(*inner));
                }
                PhysicalOp::ScorePipe {
                    input,
                    node_var,
                    model,
                    graph,
                } => {
                    stack.push(RngWork::ScorePipe {
                        node_var,
                        model,
                        graph,
                    });
                    stack.push(RngWork::Down(*input));
                }
                PhysicalOp::PprPipe {
                    input,
                    node_var,
                    seed_var,
                    damping,
                    preds,
                    graph,
                } => {
                    stack.push(RngWork::PprPipe {
                        node_var,
                        seed_var,
                        damping,
                        preds,
                        graph,
                    });
                    stack.push(RngWork::Down(*input));
                }
                leaf => out.push(leaf),
            },
            RngWork::Filter { expr, graph } => {
                let input = out.pop().expect("rewrite range scans: filter input");
                match input {
                    PhysicalOp::IndexScan {
                        pattern,
                        graph: scan_graph,
                    } => {
                        if let Some((_, o_var)) = eligible_single_pred_object_scan(&pattern) {
                            let target_var = o_var.to_string();
                            let (constraints, residual) =
                                crate::exec::range_pushdown::extract_conjunctive_constraints(
                                    &expr,
                                    &target_var,
                                );
                            if !constraints.is_empty() {
                                out.push(PhysicalOp::IndexRangeScan {
                                    pattern,
                                    graph: scan_graph,
                                    target_var,
                                    constraints,
                                    residual,
                                    filter_graph: graph,
                                });
                                continue;
                            }
                        }
                        out.push(PhysicalOp::Filter {
                            input: Box::new(PhysicalOp::IndexScan {
                                pattern,
                                graph: scan_graph,
                            }),
                            expr,
                            graph,
                        });
                    }
                    PhysicalOp::IndexRangeScan {
                        pattern,
                        graph: scan_graph,
                        target_var,
                        mut constraints,
                        residual,
                        filter_graph,
                    } => {
                        let (new_cs, new_res) =
                            crate::exec::range_pushdown::extract_conjunctive_constraints(
                                &expr,
                                &target_var,
                            );
                        let compat_residual =
                            residual.is_none() || new_res.is_none() || filter_graph == graph;
                        if !new_cs.is_empty() && compat_residual {
                            constraints.extend(new_cs);
                            let (merged_res, merged_fg) = match (residual, new_res) {
                                (Some(a), Some(b)) => {
                                    (Some(Expr::And(Box::new(a), Box::new(b))), filter_graph)
                                }
                                (Some(a), None) => (Some(a), filter_graph),
                                (None, Some(b)) => (Some(b), graph),
                                (None, None) => (None, filter_graph),
                            };
                            out.push(PhysicalOp::IndexRangeScan {
                                pattern,
                                graph: scan_graph,
                                target_var,
                                constraints,
                                residual: merged_res,
                                filter_graph: merged_fg,
                            });
                        } else {
                            out.push(PhysicalOp::Filter {
                                input: Box::new(PhysicalOp::IndexRangeScan {
                                    pattern,
                                    graph: scan_graph,
                                    target_var,
                                    constraints,
                                    residual,
                                    filter_graph,
                                }),
                                expr,
                                graph,
                            });
                        }
                    }
                    other => out.push(PhysicalOp::Filter {
                        input: Box::new(other),
                        expr,
                        graph,
                    }),
                }
            }
            RngWork::Extend { var, expr, graph } => {
                let i = out.pop().expect("rewrite range scans: extend input");
                out.push(PhysicalOp::Extend {
                    input: Box::new(i),
                    var,
                    expr,
                    graph,
                });
            }
            RngWork::Join { algorithm } => {
                let r = out.pop().expect("rewrite range scans: join right");
                let l = out.pop().expect("rewrite range scans: join left");
                out.push(PhysicalOp::Join {
                    left: Box::new(l),
                    right: Box::new(r),
                    algorithm,
                });
            }
            RngWork::Union => {
                let r = out.pop().expect("rewrite range scans: union right");
                let l = out.pop().expect("rewrite range scans: union left");
                out.push(PhysicalOp::Union(Box::new(l), Box::new(r)));
            }
            RngWork::Minus { graph } => {
                let r = out.pop().expect("rewrite range scans: minus right");
                let l = out.pop().expect("rewrite range scans: minus left");
                out.push(PhysicalOp::Minus {
                    left: Box::new(l),
                    right: Box::new(r),
                    graph,
                });
            }
            RngWork::SemiJoin { keys, graph, anti } => {
                let r = out.pop().expect("rewrite range scans: semijoin right");
                let l = out.pop().expect("rewrite range scans: semijoin left");
                out.push(wrap_semi_join(l, r, keys, graph, anti));
            }
            RngWork::LeftJoin { expr, graph } => {
                let r = out.pop().expect("rewrite range scans: leftjoin right");
                let l = out.pop().expect("rewrite range scans: leftjoin left");
                out.push(PhysicalOp::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr,
                    graph,
                });
            }
            RngWork::Group {
                group_vars,
                aggregations,
            } => {
                let i = out.pop().expect("rewrite range scans: group input");
                out.push(PhysicalOp::Group {
                    input: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
            RngWork::Project { projection } => {
                let i = out.pop().expect("rewrite range scans: project input");
                out.push(PhysicalOp::Project {
                    input: Box::new(i),
                    projection,
                });
            }
            RngWork::Distinct => {
                let i = out.pop().expect("rewrite range scans: distinct input");
                out.push(PhysicalOp::Distinct(Box::new(i)));
            }
            RngWork::Reduced => {
                let i = out.pop().expect("rewrite range scans: reduced input");
                out.push(PhysicalOp::Reduced(Box::new(i)));
            }
            RngWork::OrderBy { conditions } => {
                let i = out.pop().expect("rewrite range scans: orderby input");
                out.push(PhysicalOp::OrderBy {
                    input: Box::new(i),
                    conditions,
                });
            }
            RngWork::Slice { start, length } => {
                let i = out.pop().expect("rewrite range scans: slice input");
                out.push(PhysicalOp::Slice {
                    input: Box::new(i),
                    start,
                    length,
                });
            }
            RngWork::Service { silent, endpoint } => {
                let i = out.pop().expect("rewrite range scans: service input");
                out.push(PhysicalOp::Service {
                    silent,
                    endpoint,
                    inner: Box::new(i),
                });
            }
            RngWork::BackfillGraphVar { var, hidden } => {
                let i = out.pop().expect("rewrite range scans: backfill input");
                out.push(PhysicalOp::BackfillGraphVar {
                    input: Box::new(i),
                    var,
                    hidden,
                });
            }
            RngWork::ScorePipe {
                node_var,
                model,
                graph,
            } => {
                let i = out.pop().expect("rewrite range scans: score pipe input");
                out.push(PhysicalOp::ScorePipe {
                    input: Box::new(i),
                    node_var,
                    model,
                    graph,
                });
            }
            RngWork::PprPipe {
                node_var,
                seed_var,
                damping,
                preds,
                graph,
            } => {
                let i = out.pop().expect("rewrite range scans: ppr pipe input");
                out.push(PhysicalOp::PprPipe {
                    input: Box::new(i),
                    node_var,
                    seed_var,
                    damping,
                    preds,
                    graph,
                });
            }
            RngWork::ForEachGraph { graph } => {
                let i = out
                    .pop()
                    .expect("rewrite range scans: for_each_graph input");
                out.push(PhysicalOp::ForEachGraph {
                    graph,
                    inner: Box::new(i),
                });
            }
        }
    }
    out.pop().expect("rewrite range scans: final result")
}

/// GRAPH 算子：命名图下推到其内部模式的扫描。
/// GRAPH 图上下文递归贯穿非 BGP 算子（SPARQL 1.1 §18.2.2.6：GRAPH 作用域覆盖整个
/// 内嵌模式含子查询/MINUS/UNION——W3C subquery/negation 套件覆盖）；
/// Values/Empty/Service 无图上下文概念，Graph 自含图名，按原计划。
/// 批 K T1：与 plan_depth 同款六脊柱迭代化（帧携带当前 graph 上下文贯穿，
/// 与递归版逐字同构）；链长护栏移除（Debt #56 根治）。
fn plan_with_graph(p: &GraphPattern, graph: &GraphName) -> Result<PhysicalOp, QueryError> {
    let est = crate::optimize::HeuristicEstimator { stats: None };
    plan_with_graph_depth(
        p,
        graph,
        &PlanCtx {
            est: &est,
            wcoj: true,
            default_opt_graph: &GraphName::Default,
        },
    )
}

fn plan_with_graph_depth(
    p: &GraphPattern,
    graph: &GraphName,
    pc: &PlanCtx,
) -> Result<PhysicalOp, QueryError> {
    enum Frame<'a> {
        Extend {
            var: &'a Variable,
            expr: &'a Expr,
        },
        Filter {
            expr: &'a Expr,
        },
        JoinRight(&'a GraphPattern),
        UnionRight(&'a GraphPattern),
        MinusRight(&'a GraphPattern),
        LeftJoinRight {
            right: &'a GraphPattern,
            expr: &'a Option<Expr>,
        },
        SemiJoinRight {
            right: &'a GraphPattern,
            anti: bool,
        },
    }
    let mut spine: Vec<Frame> = Vec::new();
    let mut tail = p;
    loop {
        match tail {
            GraphPattern::Extend { inner, var, expr } => {
                spine.push(Frame::Extend { var, expr });
                tail = inner;
            }
            GraphPattern::Filter { expr, inner } => {
                spine.push(Frame::Filter { expr });
                tail = inner;
            }
            GraphPattern::Join(l, r) => {
                spine.push(Frame::JoinRight(r));
                tail = l;
            }
            GraphPattern::Union(l, r) => {
                spine.push(Frame::UnionRight(r));
                tail = l;
            }
            GraphPattern::Minus(l, r) => {
                spine.push(Frame::MinusRight(r));
                tail = l;
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                spine.push(Frame::LeftJoinRight { right, expr });
                tail = left;
            }
            GraphPattern::SemiJoin { left, right } => {
                spine.push(Frame::SemiJoinRight { right, anti: false });
                tail = left;
            }
            GraphPattern::AntiJoin { left, right } => {
                spine.push(Frame::SemiJoinRight { right, anti: true });
                tail = left;
            }
            _ => break,
        }
    }
    let mut acc = plan_with_graph_leaf(tail, graph, pc)?;
    for f in spine.into_iter().rev() {
        acc = match f {
            Frame::Extend { var, expr } => PhysicalOp::Extend {
                input: Box::new(acc),
                var: var.clone(),
                expr: expr.clone(),
                graph: graph.clone(),
            },
            Frame::Filter { expr } => PhysicalOp::Filter {
                input: Box::new(acc),
                expr: expr.clone(),
                graph: graph.clone(),
            },
            Frame::JoinRight(r) => plan_join(acc, r, graph, false, pc)?,
            Frame::UnionRight(r) => PhysicalOp::Union(
                Box::new(acc),
                Box::new(plan_with_graph_depth(r, graph, pc)?),
            ),
            Frame::MinusRight(r) => PhysicalOp::Minus {
                left: Box::new(acc),
                right: Box::new(plan_with_graph_depth(r, graph, pc)?),
                graph: graph.clone(),
            },
            Frame::SemiJoinRight { right, anti } => {
                plan_semi_join(acc, right, graph, false, anti, pc)?
            }
            Frame::LeftJoinRight { right, expr } => PhysicalOp::LeftJoin {
                left: Box::new(acc),
                right: Box::new(plan_with_graph_depth(right, graph, pc)?),
                expr: expr.clone(),
                graph: graph.clone(),
            },
        };
    }
    Ok(acc)
}

/// plan_with_graph 脊柱底（非脊柱节点）：原其余臂（Subquery/Project 图上下文
/// 贯穿逻辑不动；递归有界——组嵌套/子查询 parser 封顶）
fn plan_with_graph_leaf(
    p: &GraphPattern,
    graph: &GraphName,
    pc: &PlanCtx,
) -> Result<PhysicalOp, QueryError> {
    Ok(match p {
        GraphPattern::Bgp(pats) => plan_bgp(pats, graph, pc)?,
        GraphPattern::Path {
            subject,
            path,
            object,
        } => PhysicalOp::PathScan {
            subject: subject.clone(),
            path: path.clone(),
            object: object.clone(),
            graph: graph.clone(),
        },
        GraphPattern::Subquery { .. }
        | GraphPattern::Project { .. }
        | GraphPattern::Group { .. }
        | GraphPattern::Distinct(_)
        | GraphPattern::Reduced(_)
        | GraphPattern::OrderBy { .. }
        | GraphPattern::Slice { .. }
        | GraphPattern::Values { .. }
            if matches!(graph, GraphName::Named(_) | GraphName::Variable(_)) =>
        {
            PhysicalOp::ForEachGraph {
                graph: graph.clone(),
                inner: Box::new(plan_leaf(p, pc)?),
            }
        }
        GraphPattern::Subquery {
            algebra,
            projection,
        } => {
            // 子查询作用域隔离（批 J T5 基址子项，M-4）：图变量被投影裁剪
            // （且非 `SELECT *`）时，外层 GRAPH ?g 的 {g→G'} 绑定不注入内层
            // ——内层模式按活动图逐图求值、图变量按自由变量匹配（§18.2.2.4
            // 子查询作用域 + §18.2.2.6，subquery#subquery03 锚）；投影含 `*`
            // 或图变量 → 保持预绑定（join 语义，subquery#subquery02 锚）
            let (inner_graph, backfill) = subquery_graph(projection, graph);
            // 批 J T5 评审 M-1：Enumerate 上下文内图身份回填源（隐藏变量）经
            // 全部子查询投影保留——最深 Subquery 边界（backfill=Some）经
            // BackfillGraphVar 回填到外层 ?g（§18.2.2.6 μ ∪ {var:i}），
            // 嵌套内层子查询（backfill=None）原样穿透不裁剪
            let hidden = match &inner_graph {
                GraphName::Enumerate { backfill: Some(h) } => Some(h.clone()),
                _ => None,
            };
            let mut proj = projection.clone();
            if let Some(h) = &hidden {
                proj.push(h.clone());
            }
            let inner = plan_with_graph_depth(algebra, &inner_graph, pc)?;
            match backfill {
                Some(v) => PhysicalOp::BackfillGraphVar {
                    var: v,
                    hidden: hidden.expect("backfill 存在 ⟺ 投影裁剪 ⟺ Enumerate 回填源"),
                    input: Box::new(PhysicalOp::Project {
                        // 子查询投影 + 图身份回填源保留（hidden 不属子查询结果，
                        // 边界回填后由 BackfillGraphVar 移除）
                        input: Box::new(inner),
                        projection: proj,
                    }),
                },
                None => PhysicalOp::Project {
                    input: Box::new(inner),
                    projection: proj,
                },
            }
        }
        // 子查询投影包装（批 J T5 基址子项，M-4）：`{ select ?x where {?x ?p ?g} }`
        // 内层 BGP 外有 Project 节点——此前经 `_ => plan(p)` 兜底丢失图上下文
        // （退化默认图扫描 → 0 行，subquery#subquery03 0/2 行红步根因）；显式分支
        // 保持图上下文穿透（SPARQL 1.1 §18.2.2.6：GRAPH 内子查询按活动图求值，
        // 与 Subquery 分支同源一致，sq02/sq03 双侧转绿）。
        // 批 J T5 评审 M-1 同分支扩展：Enumerate 上下文（投影裁剪图变量）时，
        // 图身份回填源（隐藏变量）追加进投影——图名经子查询内层 Project 保留，
        // GRAPH 边界（Subquery 分支 BackfillGraphVar）回填到外层 ?g
        GraphPattern::Project { inner, projection } => {
            let mut proj = projection.clone();
            if let GraphName::Enumerate { backfill: Some(h) } = graph {
                proj.push(h.clone());
            }
            PhysicalOp::Project {
                input: Box::new(plan_with_graph_depth(
                    inner,
                    &subquery_graph(&proj, graph).0,
                    pc,
                )?),
                projection: proj,
            }
        }
        GraphPattern::Group {
            inner,
            group_vars,
            aggregations,
        } => PhysicalOp::Group {
            input: Box::new(plan_with_graph_depth(inner, graph, pc)?),
            group_vars: group_vars.clone(),
            aggregations: aggregations.clone(),
        },
        GraphPattern::Distinct(inner) => {
            PhysicalOp::Distinct(Box::new(plan_with_graph_depth(inner, graph, pc)?))
        }
        GraphPattern::Reduced(inner) => {
            PhysicalOp::Reduced(Box::new(plan_with_graph_depth(inner, graph, pc)?))
        }
        GraphPattern::OrderBy { inner, conditions } => PhysicalOp::OrderBy {
            input: Box::new(plan_with_graph_depth(inner, graph, pc)?),
            conditions: conditions.clone(),
        },
        GraphPattern::Slice {
            inner,
            start,
            length,
        } => PhysicalOp::Slice {
            input: Box::new(plan_with_graph_depth(inner, graph, pc)?),
            start: *start,
            length: *length,
        },
        GraphPattern::Empty => graph_identity(graph),
        // Issue `#145` / B6: 显式保持 SemiJoin/AntiJoin 的活动图上下文（绝不落入 plan_leaf 丢失 <G>）
        GraphPattern::SemiJoin { .. } | GraphPattern::AntiJoin { .. } => {
            plan_with_graph_depth(p, graph, pc)?
        }
        // Values/Graph/Service 与脊柱六形态（已由 plan_with_graph_depth
        // 展开）落兜底：Graph 臂经 plan_leaf → plan_with_graph_depth 重入图下推
        _ => plan_leaf(p, pc)?,
    })
}

/// 执行物理计划（volcano 迭代器的 v1 物化简化：返回 Vec<Bindings>）。
/// 批 J T1（ADR-J1）：表达式错误经 Result 通道传播——UnknownFunction 为查询级
/// 静态性错误向上传播；值类型错误在 Filter/Extend/聚合/COALESCE 各落点按现状回落。
/// 批 K T1（ADR-K1，Debt #56 根治）：六脊柱形态（Extend/Filter/Join-left/
/// Union-left/Minus-left/LeftJoin-left）迭代化——while-let 沿 input/left 下行
/// 收帧，脊柱底经 `execute_leaf` 执行（递归有界），`.rev()` 自底向上逐帧应用
/// （与递归版逐层同构：帧语义逐字对照）；MAX_EXEC_DEPTH=256 兜底保留
/// （残余有界面：组嵌套/子查询/EXISTS 重入，见常量注释）。
/// 批 Q2 T5（ADR-Q2-5，Debt #62 清偿）：`row_cap` LIMIT 下推白名单线程化——
/// 1:1 算子（Project/Extend/Reduced/BackfillGraphVar/Values 截断）透传，
/// Slice(start,n) → 子 cap=start+n（与上层 cap 取 min），减产/定序算子
/// （Filter/Join/Union/Minus/LeftJoin/OrderBy/Group/Distinct/PathScan/Service）
/// 一律阻断（None）；Scan 应用 cap 早停（产出截断 = 扫描序前缀，无 ORDER BY
/// 时与全量物化再切片逐字等值——结果序即交付序）。
pub fn execute<G: Graph>(
    op: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    execute_guarded(op, ctx).map(|t| t.rows)
}

pub(crate) fn execute_guarded<G: Graph>(
    op: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
) -> Result<TrackedRows, ExprError> {
    execute_guarded_at(op, ctx, 0)
}

pub(crate) fn execute_guarded_at<G: Graph>(
    op: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    execute_inner_tracked(op, ctx, depth, None)
}

#[inline]
fn tracked_from_rows(rows: Vec<Bindings>) -> Result<TrackedRows, ExprError> {
    let mut mem = MemoryScopeGuard::new();
    if mem.has_lease() && !rows.is_empty() {
        mem.charge(estimate_rows_bytes(&rows))?;
        mem.flush_pending()?;
    }
    Ok(TrackedRows::new(rows, mem))
}

/// execute_inner 脊柱帧（模块级，execute_inner_tracked/apply_frame_tracked 共享）：六形态，
/// 帧携带各自的 graph/expr/右支引用（帧语义与递归版逐字对照，见 apply_frame_tracked）
///
/// 已知差异登记（批 K T1 双审 A M-1，不修仅登记）：递归版 Filter/Extend 臂以
/// 影子 ctx（fctx/ectx，活动图随帧 graph 字段）递归执行输入子树——子树内
/// **无 graph 字段的表达式求值节点**（OrderBy order_key / Group eval_agg）
/// 会继承该活动图；迭代版脊柱底以原始 ctx 执行（帧自身 expr 求值仍经影子
/// ctx，等价），上述 exotic 形态（GRAPH 内 FILTER 包裹含 ORDER BY/聚合
/// EXISTS 的子查询）下活动图退为 Default。旧行为疑似意外泄漏而非有意语义
/// （active_graph 唯一有意消费点 = exists_match 的 EXISTS 求值），v2 给
/// OrderBy/Group 补 graph 上下文字段时一并裁决。
enum ExecFrame<'a> {
    Filter {
        expr: &'a Expr,
        graph: &'a GraphName,
    },
    Extend {
        var: &'a Variable,
        expr: &'a Expr,
        graph: &'a GraphName,
    },
    JoinRight {
        right: &'a PhysicalOp,
        algorithm: &'a join::JoinAlgorithm,
    },
    UnionRight(&'a PhysicalOp),
    MinusRight {
        right: &'a PhysicalOp,
        graph: &'a GraphName,
        /// 批 T ADR-T7（Debt #51）：图变量是否在两侧均以**数据变量**身份出现
        ///（出现则按普通变量参与 §18.5 共享判定，不再排除出共享集合）
        gv_shared: bool,
    },
    LeftJoinRight {
        right: &'a PhysicalOp,
        expr: &'a Option<Expr>,
        graph: &'a GraphName,
    },
    SemiJoinRight {
        right: &'a PhysicalOp,
        keys: &'a [Variable],
        graph: &'a GraphName,
        anti: bool,
    },
}

fn execute_inner<G: Graph>(
    op: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
    row_cap: Option<usize>,
) -> Result<Vec<Bindings>, ExprError> {
    execute_inner_tracked(op, ctx, depth, row_cap).map(|t| t.rows)
}

pub(crate) fn execute_inner_tracked<G: Graph>(
    op: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
    row_cap: Option<usize>,
) -> Result<TrackedRows, ExprError> {
    if depth >= MAX_EXEC_DEPTH {
        return Err(ExprError::Value(format!(
            "execution depth exceeds limit {MAX_EXEC_DEPTH} (deep review C-1 backstop; plan guard bypass)"
        )));
    }
    // row_cap 白名单下行（ADR-Q2-5）：1:1 脊柱帧 Extend 透传；Filter/Join/Union/
    // Minus/LeftJoin 帧为减产/定序算子——阻断（子树按 None 执行）
    let mut spine: Vec<ExecFrame> = Vec::new();
    let mut tail = op;
    let mut cap = row_cap;
    loop {
        match tail {
            PhysicalOp::Filter { input, expr, graph } => {
                spine.push(ExecFrame::Filter { expr, graph });
                cap = None;
                tail = input;
            }
            PhysicalOp::Extend {
                input,
                var,
                expr,
                graph,
            } => {
                spine.push(ExecFrame::Extend { var, expr, graph });
                tail = input;
            }
            PhysicalOp::Join {
                left,
                right,
                algorithm,
            } => {
                spine.push(ExecFrame::JoinRight { right, algorithm });
                cap = None;
                tail = left;
            }
            PhysicalOp::Union(l, r) => {
                spine.push(ExecFrame::UnionRight(r));
                cap = None;
                tail = l;
            }
            PhysicalOp::Minus { left, right, graph } => {
                // 批 T ADR-T7（Debt #51）：图变量双侧数据变量化判定（Jena 逐图语义
                // 下 ?g 仅经两侧模式内容绑定时才构成共享变量——F1/F3 形态对齐锚）
                let gv_shared = match graph {
                    GraphName::Variable(v) => {
                        phys_op_has_data_var(left, &v.0) && phys_op_has_data_var(right, &v.0)
                    }
                    _ => false,
                };
                spine.push(ExecFrame::MinusRight {
                    right,
                    graph,
                    gv_shared,
                });
                cap = None;
                tail = left;
            }
            PhysicalOp::LeftJoin {
                left,
                right,
                expr,
                graph,
            } => {
                spine.push(ExecFrame::LeftJoinRight { right, expr, graph });
                cap = None;
                tail = left;
            }
            PhysicalOp::SemiJoin {
                left,
                right,
                keys,
                graph,
            } => {
                spine.push(ExecFrame::SemiJoinRight {
                    right,
                    keys,
                    graph,
                    anti: false,
                });
                cap = None;
                tail = left;
            }
            PhysicalOp::AntiJoin {
                left,
                right,
                keys,
                graph,
            } => {
                spine.push(ExecFrame::SemiJoinRight {
                    right,
                    keys,
                    graph,
                    anti: true,
                });
                cap = None;
                tail = left;
            }
            _ => break,
        }
    }
    // 脊柱底（非脊柱算子）：递归有界（组嵌套/子查询 parser 封顶）
    let mut tracked = execute_leaf_tracked(tail, ctx, depth, cap)?;
    // 自底向上逐帧应用（最内层先，与递归展开序同构）
    for f in spine.into_iter().rev() {
        tracked = apply_frame_tracked(f, tracked, ctx, depth)?;
    }
    Ok(tracked)
}

/// 脊柱帧应用（与递归版逐字同构——每分支注释引用原递归臂语义）：
/// 自底向上（最内层先应用），帧携带各自的 graph 上下文派生影子 ctx 并全程传递 `TrackedRows`
fn apply_frame_tracked<G: Graph>(
    f: ExecFrame<'_>,
    tracked: TrackedRows,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    Ok(match f {
        ExecFrame::Filter { expr, graph } => {
            // 同原 Filter 臂：expr 求值携带活动图上下文（影子 ctx 派生）；
            // 值类型错误 → false（行被过滤）；UnknownFunction → 传播
            let fctx = ctx.with_active_graph(graph);
            let TrackedRows { rows, mut mem } = tracked;
            let track = mem.has_lease();
            let mut out = Vec::new();
            for row in rows {
                if eval_filter(expr, &row, &fctx)? {
                    out.push(row);
                }
            }
            if track {
                mem.adjust_to(estimate_rows_bytes(&out))?;
            }
            TrackedRows::new(out, mem)
        }
        ExecFrame::Extend { var, expr, graph } => {
            // 同原 Extend 臂：BIND 表达式携带活动图；值类型错误不绑定、行保留；
            // UnknownFunction 查询级错误向上传播（ADR-J1）
            let ectx = ctx.with_active_graph(graph);
            let TrackedRows { mut rows, mut mem } = tracked;
            let track = mem.has_lease();
            for row in &mut rows {
                let old_bytes = if track {
                    estimate_bindings_bytes(row)
                } else {
                    0
                };
                match eval_expr(expr, row, &ectx) {
                    Ok(t) => {
                        row.insert(var.0.clone(), t);
                        if track {
                            let new_bytes = estimate_bindings_bytes(row);
                            if new_bytes > old_bytes {
                                mem.charge(new_bytes - old_bytes)?;
                            }
                        }
                    }
                    Err(e) if e.is_static() => return Err(e),
                    Err(_) => {}
                }
            }
            if track {
                mem.adjust_to(estimate_rows_bytes(&rows))?;
            }
            TrackedRows::new(rows, mem)
        }
        ExecFrame::JoinRight { right, algorithm } => {
            // 同原 Join 臂：右支经 join 模块执行（持左支内存守卫净差额消费）
            join::execute_join_tracked(tracked, right, algorithm, ctx, depth)?
        }
        ExecFrame::UnionRight(r) => {
            // 同原 Union 臂：先左后右拼接（行序无语义依赖但与递归版同序）
            let mut out = tracked;
            let right_tracked = execute_inner_tracked(r, ctx, depth + 1, None)?;
            out.rows.extend(right_tracked.rows);
            out.mem.absorb(right_tracked.mem)?;
            if out.mem.has_lease() {
                out.mem.flush_pending()?;
            }
            out
        }
        ExecFrame::MinusRight {
            right,
            graph,
            gv_shared,
        } => {
            // 同原 Minus 臂（SPARQL 1.1 §18.5 + 批 J T2/T5 图变量排除逻辑逐字搬）：
            // GRAPH ?g 的图变量是 GRAPH 算子级绑定（§18.2.2.6），不并入 MINUS 共享
            // 变量集合；Enumerate 上下文隐藏变量同属 GRAPH 级绑定一并排除
            // 批 T ADR-T7（Debt #51 清偿）：右支按活动图求值（Jena 6.1.0 实证对照——
            // GRAPH ?g { A MINUS B } 的 B 在活动图内求值；LeftJoin 臂影子 ctx 同型先例）。
            let right_tracked =
                execute_inner_tracked(right, &ctx.with_active_graph(graph), depth + 1, None)?;
            if right_tracked.rows.is_empty() || tracked.rows.is_empty() {
                drop(right_tracked);
                return Ok(tracked);
            }
            let TrackedRows { rows, mut mem } = tracked;
            let track = mem.has_lease();
            let TrackedRows {
                rows: r,
                mem: right_mem,
            } = right_tracked;
            let exclude = match graph {
                // 批 T ADR-T7：图变量双侧均已数据变量化 → 按普通变量判定（不排除）
                _ if gv_shared => None,
                GraphName::Variable(v) => Some(v.0.as_str()),
                GraphName::Enumerate { backfill: Some(h) } => Some(h.0.as_str()),
                _ => None,
            };
            let out: Vec<Bindings> = if rows.len().saturating_mul(r.len()) <= 256 {
                rows.into_iter()
                    .filter(|row| !r.iter().any(|rr| minus_compatible(row, rr, exclude)))
                    .collect()
            } else {
                let mut inv: HashMap<(&str, Term), Vec<usize>> = HashMap::new();
                for (ri, rr) in r.iter().enumerate() {
                    ctx.tick_checkpoint()?;
                    for (k, v) in rr {
                        if Some(k.as_str()) == exclude {
                            continue;
                        }
                        inv.entry((k.as_str(), canonical_term_for_key(v)))
                            .or_default()
                            .push(ri);
                    }
                }
                let mut seen_epoch = vec![0u32; r.len()];
                let mut epoch = 0u32;
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    ctx.tick_checkpoint()?;
                    epoch = epoch.wrapping_add(1);
                    if epoch == 0 {
                        seen_epoch.fill(0);
                        epoch = 1;
                    }
                    let mut excluded = false;
                    for (k, v) in &row {
                        if Some(k.as_str()) == exclude {
                            continue;
                        }
                        if let Some(cands) = inv.get(&(k.as_str(), canonical_term_for_key(v))) {
                            for &ri in cands {
                                if seen_epoch[ri] == epoch {
                                    continue;
                                }
                                seen_epoch[ri] = epoch;
                                if minus_compatible(&row, &r[ri], exclude) {
                                    excluded = true;
                                    break;
                                }
                            }
                        }
                        if excluded {
                            break;
                        }
                    }
                    if !excluded {
                        out.push(row);
                    }
                }
                out
            };
            drop(r);
            drop(right_mem);
            if track {
                mem.adjust_to(estimate_rows_bytes(&out))?;
            }
            TrackedRows::new(out, mem)
        }
        ExecFrame::LeftJoinRight { right, expr, graph } => {
            // 同原 LeftJoin 臂：OPTIONAL 过滤表达式按活动图求值（影子 ctx 携带）
            let lj_ctx = ctx.with_active_graph(graph);
            join::execute_left_join_tracked(tracked, right, expr.as_ref(), &lj_ctx, depth)?
        }
        ExecFrame::SemiJoinRight {
            right,
            keys,
            graph,
            anti,
        } => crate::exec::semi_join::execute_semi_join_bindings(
            tracked, right, keys, graph, anti, ctx, depth,
        )?,
    })
}

/// 批 BL（ADR-BL1）：IndexScan 计数镜像——与 execute_scan 同路由
/// （FROM override / Named / Variable 三态），循环体只累加不物化。
/// Named 形态走 Graph::count_quads_in_graph（DiskGraph 覆写 = 索引前缀
/// range 长度，零 decode）；其余形态迭代计数（语义等位，物化已省）。
/// 每 1024 次命中做一次护栏硬检（墙钟/取消——与 row_checkpoint 同口径；
/// 行配额不适用：无行物化）。
pub(crate) fn count_scan<G: Graph>(
    pat: &TriplePattern,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<usize, ExprError> {
    if depth >= MAX_EXEC_DEPTH {
        return Err(ExprError::Value(format!(
            "execution depth exceeds limit {MAX_EXEC_DEPTH} (count scan)"
        )));
    }
    // 谓语位与 execute_scan 同口径：具名 IRI 下推 / 变量谓语绑定复用
    let p_filter = match &pat.p {
        PredicatePat::Iri(s) => Some(NamedNode::new(s.clone())),
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => {
            // 批 BL：变量谓语未绑定（count-all 形态）——p=None 走图计数接口
            // （全图 range 长度，O(log n)；谓语变量语义 = 不过滤谓语 ✓）
            let _ = v;
            None
        }
        PredicatePat::Path(_) => return Ok(0),
    };
    let s_filter = subject_filter(&pat.s, None);
    let o_filter = object_filter(&pat.o, None);
    let mut count = 0usize;
    let mut checkpoint_at = 1usize << 10;
    match graph {
        GraphName::Default => {
            if let Some(gn) = &ctx.active_default_graph {
                let c = ctx.graph.count_quads_in_graph(
                    gn,
                    s_filter.as_ref(),
                    p_filter.as_ref(),
                    o_filter.as_ref(),
                );
                ctx.check_graph_error()?;
                return Ok(c);
            }
            if ctx.has_dataset() && ctx.from_default.len() == 1 {
                // 单 FROM 图：命名图计数直达（零 decode）；多 FROM 并集去重
                // 语义不能简单相加——下方迭代路径保语义
                let gn = &ctx.from_default[0];
                let c = ctx.graph.count_quads_in_graph(
                    gn,
                    s_filter.as_ref(),
                    p_filter.as_ref(),
                    o_filter.as_ref(),
                );
                ctx.check_graph_error()?;
                return Ok(c);
            }
            if !ctx.has_dataset() && !ctx.union_default {
                // 默认图零物化计数直达（O(1) 全图基数 / O(log N) 前缀计数，零 decode）
                let c =
                    ctx.graph
                        .count_quads(s_filter.as_ref(), p_filter.as_ref(), o_filter.as_ref());
                ctx.check_graph_error()?;
                return Ok(c);
            }
            for _quad in
                ctx.default_view_quads(s_filter.as_ref(), p_filter.as_ref(), o_filter.as_ref())
            {
                count += 1;
                if count >= checkpoint_at {
                    let mut cancelled = false;
                    crate::exec::guard::check(&mut cancelled)?;
                    crate::exec::guard::check_records(count as u64)?;
                    checkpoint_at = count + (1usize << 10);
                }
            }
            ctx.check_graph_error()?;
        }
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            if !ctx.graph_in_dataset(gn) {
                return Ok(0);
            }
            let c = ctx.graph.count_quads_in_graph(
                gn,
                s_filter.as_ref(),
                p_filter.as_ref(),
                o_filter.as_ref(),
            );
            ctx.check_graph_error()?;
            return Ok(c);
        }
        GraphName::Variable(gvar) => {
            let _ = gvar;
            let graphs: Vec<NamedNode> = ctx.dataset_named_graphs().into_iter().cloned().collect();
            for gn in graphs {
                if !ctx.graph_in_dataset(&gn) {
                    continue;
                }
                count += ctx.graph.count_quads_in_graph(
                    &gn,
                    s_filter.as_ref(),
                    p_filter.as_ref(),
                    o_filter.as_ref(),
                );
                ctx.check_graph_error()?;
                if count >= checkpoint_at {
                    let mut cancelled = false;
                    crate::exec::guard::check(&mut cancelled)?;
                    crate::exec::guard::check_records(count as u64)?;
                    checkpoint_at = count + (1usize << 10);
                }
            }
        }
        GraphName::Enumerate { .. } => {
            let rows = execute_scan(pat, graph, ctx, None, None)?;
            return Ok(rows.len());
        }
    }
    Ok(count)
}

/// 批 BK（ADR-BK1，R2 续轮）：有界流式拉取器——Slice(n) 消费面。
///
/// **取代批 BJ 的 Vec 版窗口倍增实现**：旧实现左支不足量时按 `consumed+window`
/// 从头重拉左子树——重拉在多层 join 链上**按层复合放大**（外层要 n 行 → 次层
/// 拉 3n → 内层拉 9n → 驱动扫描扫全量），实测 5 层链上 LIMIT 100 与无 LIMIT
/// 几乎同耗（N2 702ms vs 848ms——特化名存实亡）。流式版每左行恰好流过一次，
/// 窗口机制消失，语义不变：产出 = 全量结果前 n 行（同序同行，无子集偏差）。
///
/// 支持形态（构建失败 → None 回退常规全量路径）：
/// - IndexScan（驱动）：分块拉取（块倍增、块内跳过已发行——扫描级重拉
///   摊销 2×，不经过 join 复合）；
/// - Join{IndexNestedLoop, 右支 IndexScan}：左行按需拉取 + 右支逐行下推
///   点查，合并行缓冲 ≤ k；
/// - Union：左流尽接右流（左支足量不触右支）；
/// - Project / Reduced：1:1 映射；Filter：流上过滤。LeftJoin/Group/OrderBy/
///   Distinct/Extend/Service 等其余形态不进（减产/定序算子语义面，批 Q2
///   row_cap 白名单同族保守边界）。
enum CappedBranch<'a> {
    Puller(Box<CappedPuller<'a>>),
    LazyOp {
        op: &'a PhysicalOp,
        buf: std::vec::IntoIter<Bindings>,
        exhausted: bool,
    },
}

impl<'a> CappedBranch<'a> {
    fn build(op: &'a PhysicalOp, chunk_hint: usize, depth: usize) -> Self {
        match CappedPuller::build(op, chunk_hint, depth) {
            Some(p) => CappedBranch::Puller(Box::new(p)),
            None => CappedBranch::LazyOp {
                op,
                buf: Vec::new().into_iter(),
                exhausted: false,
            },
        }
    }

    fn pull<G: Graph>(
        &mut self,
        ctx: &ExecCtx<'_, G>,
        k: usize,
        depth: usize,
    ) -> Result<Vec<Bindings>, ExprError> {
        match self {
            CappedBranch::Puller(p) => p.pull(ctx, k, depth),
            CappedBranch::LazyOp { op, buf, exhausted } => {
                let mut out = Vec::new();
                for row in buf.by_ref() {
                    out.push(row);
                    if out.len() >= k {
                        return Ok(out);
                    }
                }
                if *exhausted {
                    return Ok(out);
                }
                *exhausted = true;
                let rows = execute_inner(op, ctx, depth, None)?;
                let mut iter = rows.into_iter();
                while out.len() < k {
                    let Some(row) = iter.next() else { break };
                    out.push(row);
                }
                *buf = iter.collect::<Vec<_>>().into_iter();
                Ok(out)
            }
        }
    }
}

struct BranchCursor {
    target_var: String,
    cursor: rena_storage::TermCursor,
    bound_target_check: Option<Term>,
}

struct ActiveRightCursorState {
    left_row: Bindings,
    bc: BranchCursor,
    matched_any: bool,
}

struct ActiveJoinUnionState {
    left_row: Bindings,
    branch_idx: usize,
    cursor: Option<BranchCursor>,
}

fn try_open_branch_cursor<G: Graph>(
    left_row: &Bindings,
    probe: &PreparedRightProbe<'_>,
    ctx: &ExecCtx<'_, G>,
) -> Option<BranchCursor> {
    let PreparedRightProbe::Ready {
        g_id,
        p_ord,
        sv,
        rhs: DirectRhs::Var(ov),
    } = probe
    else {
        return None;
    };
    if let Some(s_term) = left_row.get(*sv) {
        if term_has_lang(s_term) {
            return None;
        }
        let cursor = ctx
            .graph
            .open_subject_pred_object_cursor(*g_id, *p_ord, s_term)?;
        return Some(BranchCursor {
            target_var: (*ov).to_string(),
            cursor,
            bound_target_check: left_row.get(*ov).cloned(),
        });
    }
    if let Some(o_term) = left_row.get(*ov) {
        if term_has_lang(o_term) {
            return None;
        }
        let cursor = ctx
            .graph
            .open_object_pred_subject_cursor(*g_id, *p_ord, o_term)?;
        return Some(BranchCursor {
            target_var: (*sv).to_string(),
            cursor,
            bound_target_check: None,
        });
    }
    None
}

enum CursorPullStatus {
    YieldedLimit,
    Finished { left_row: Bindings },
}

fn pull_from_active_cursor<G: Graph>(
    mut state: ActiveRightCursorState,
    emit_unmatched: bool,
    filter: Option<(&Expr, &ExecCtx<'_, G>)>,
    ctx: &ExecCtx<'_, G>,
    out: &mut Vec<Bindings>,
    k: usize,
) -> Result<(CursorPullStatus, Option<ActiveRightCursorState>), ExprError> {
    while out.len() < k {
        match state.bc.cursor.next() {
            Some(Ok(term)) => {
                ctx.tick_checkpoint()?;
                let mut merged = state.left_row.clone();
                if let Some(ref expected) = state.bc.bound_target_check {
                    if !term_same_term(expected, &term) {
                        continue;
                    }
                } else {
                    merged.insert(state.bc.target_var.clone(), term);
                }
                if let Some((expr, fctx)) = filter {
                    if !eval_filter(expr, &merged, fctx)? {
                        continue;
                    }
                }
                ctx.row_checkpoint()?;
                state.matched_any = true;
                out.push(merged);
            }
            Some(Err(e)) => return Err(ExprError::from_storage(e)),
            None => {
                ctx.check_graph_error()?;
                if emit_unmatched && !state.matched_any {
                    ctx.row_checkpoint()?;
                    out.push(state.left_row);
                    return Ok((
                        CursorPullStatus::Finished {
                            left_row: Bindings::new(),
                        },
                        None,
                    ));
                }
                return Ok((
                    CursorPullStatus::Finished {
                        left_row: state.left_row,
                    },
                    None,
                ));
            }
        }
    }
    Ok((CursorPullStatus::YieldedLimit, Some(state)))
}

#[inline]
fn intersect_ranges_with(outer: &[(u64, u64)], min_id: u64, max_id: u64) -> Vec<(u64, u64)> {
    outer
        .iter()
        .filter_map(|&(lo, hi)| {
            let a = lo.max(min_id);
            let b = hi.min(max_id);
            (a <= b).then_some((a, b))
        })
        .collect()
}

/// `'static` 有序范围游标流（支持单段扫描与 `{0xB, 0xC}` 双游标值序归并）。
pub(crate) enum OrderedRangeStream {
    Single(rena_storage::PredObjectRangeCursor),
    MergeIntDec {
        int_cur: rena_storage::PredObjectRangeCursor,
        dec_cur: rena_storage::PredObjectRangeCursor,
        int_head: Option<(u64, u64)>,
        dec_head: Option<(u64, u64)>,
        desc: bool,
    },
}

impl OrderedRangeStream {
    pub(crate) fn open<G: Graph>(
        graph: &G,
        g_id: u64,
        p_ord: u32,
        outer: &[(u64, u64)],
        tags: rena_storage::PredObjectTagMask,
        desc: bool,
        ordered: bool,
    ) -> Result<Option<Self>, ExprError> {
        if ordered
            && tags.has_int
            && tags.has_dec
            && !tags.has_bool
            && !tags.has_dbl
            && !tags.has_dt
            && !tags.has_dict
        {
            let int_ranges = intersect_ranges_with(
                outer,
                rena_rdf::inline_term::INLINE_INT_MIN_ID,
                rena_rdf::inline_term::INLINE_INT_MAX_ID,
            );
            let dec_ranges = intersect_ranges_with(
                outer,
                rena_rdf::inline_term::INLINE_DEC_MIN_ID,
                rena_rdf::inline_term::INLINE_DEC_MAX_ID,
            );
            if !int_ranges.is_empty() && !dec_ranges.is_empty() {
                let Some(mut int_cur) =
                    graph.open_pred_object_range_cursor(g_id, p_ord, int_ranges, desc)
                else {
                    return Ok(None);
                };
                let Some(mut dec_cur) =
                    graph.open_pred_object_range_cursor(g_id, p_ord, dec_ranges, desc)
                else {
                    return Ok(None);
                };
                let int_head = int_cur
                    .next()
                    .transpose()
                    .map_err(ExprError::from_storage)?;
                let dec_head = dec_cur
                    .next()
                    .transpose()
                    .map_err(ExprError::from_storage)?;
                return Ok(Some(Self::MergeIntDec {
                    int_cur,
                    dec_cur,
                    int_head,
                    dec_head,
                    desc,
                }));
            }
        }
        let Some(cur) = graph.open_pred_object_range_cursor(g_id, p_ord, outer.to_vec(), desc)
        else {
            return Ok(None);
        };
        Ok(Some(Self::Single(cur)))
    }

    pub(crate) fn next_pair(&mut self) -> Result<Option<(u64, u64)>, ExprError> {
        match self {
            Self::Single(cur) => cur.next().transpose().map_err(ExprError::from_storage),
            Self::MergeIntDec {
                int_cur,
                dec_cur,
                int_head,
                dec_head,
                desc,
            } => match (*int_head, *dec_head) {
                (None, None) => Ok(None),
                (Some(ip), None) => {
                    *int_head = int_cur
                        .next()
                        .transpose()
                        .map_err(ExprError::from_storage)?;
                    Ok(Some(ip))
                }
                (None, Some(dp)) => {
                    *dec_head = dec_cur
                        .next()
                        .transpose()
                        .map_err(ExprError::from_storage)?;
                    Ok(Some(dp))
                }
                (Some(ip), Some(dp)) => {
                    let iv = (rena_rdf::inline_term::decode_inline_i64(ip.1)
                        .ok_or_else(|| ExprError::Storage(format!("invalid 0xB id {:#x}", ip.1)))?
                        as i128)
                        * 1_000_000;
                    let dv = rena_rdf::inline_term::decode_inline_decimal_scaled(dp.1)
                        .ok_or_else(|| ExprError::Storage(format!("invalid 0xC id {:#x}", dp.1)))?
                        as i128;
                    let take_int = if *desc { iv > dv } else { iv <= dv };
                    if take_int {
                        *int_head = int_cur
                            .next()
                            .transpose()
                            .map_err(ExprError::from_storage)?;
                        Ok(Some(ip))
                    } else {
                        *dec_head = dec_cur
                            .next()
                            .transpose()
                            .map_err(ExprError::from_storage)?;
                        Ok(Some(dp))
                    }
                }
            },
        }
    }
}

enum RangePullState {
    Uninit,
    Streaming {
        stream: OrderedRangeStream,
        segments: crate::exec::range_pushdown::ActiveRangeSegments,
    },
    Fallback(std::vec::IntoIter<Bindings>),
    Exhausted,
}

enum CappedPuller<'a> {
    Empty {
        consumed: bool,
    },
    Values {
        vars: &'a [Variable],
        rows: &'a [Vec<Option<Term>>],
        pos: usize,
    },
    Scan {
        pattern: &'a TriplePattern,
        graph: &'a GraphName,
        /// 已发行数（重拉块内跳过基准）
        emitted: usize,
        /// 当前块大小（倍增）
        chunk: usize,
        buf: std::vec::IntoIter<Bindings>,
        exhausted: bool,
    },
    IndexRange {
        source_op: &'a PhysicalOp,
        pattern: &'a TriplePattern,
        graph: &'a GraphName,
        constraints: &'a [crate::exec::range_pushdown::ScalarRangeConstraint],
        residual: Option<&'a Expr>,
        filter_graph: &'a GraphName,
        order_desc: Option<bool>,
        state: Box<RangePullState>,
    },
    Join {
        left: Box<CappedPuller<'a>>,
        rpattern: &'a TriplePattern,
        rgraph: &'a GraphName,
        probe: Option<PreparedRightProbe<'a>>,
        /// 尚未探测右支的左行缓冲（逐行按需探测，避免全探浪费）
        left_buf: std::collections::VecDeque<Bindings>,
        /// 已合并未交付行（缓冲上界 = 拉取批量）
        pending: std::collections::VecDeque<Bindings>,
        active_cursor: Option<ActiveRightCursorState>,
        exhausted: bool,
    },
    LeftJoin {
        left: Box<CappedPuller<'a>>,
        rpattern: &'a TriplePattern,
        rgraph: &'a GraphName,
        expr: Option<&'a Expr>,
        lgraph: &'a GraphName,
        probe: Option<PreparedRightProbe<'a>>,
        left_buf: std::collections::VecDeque<Bindings>,
        pending: std::collections::VecDeque<Bindings>,
        active_cursor: Option<ActiveRightCursorState>,
        exhausted: bool,
    },
    JoinUnion {
        left: Box<CappedPuller<'a>>,
        branches: Vec<(&'a TriplePattern, &'a GraphName)>,
        probes: Option<Vec<PreparedRightProbe<'a>>>,
        left_buf: std::collections::VecDeque<Bindings>,
        pending: std::collections::VecDeque<Bindings>,
        active_union: Option<ActiveJoinUnionState>,
        exhausted: bool,
    },
    Union {
        /// None = 左支已尽（切右支）；右支支持 LazyOp 惰性回落
        left: Option<Box<CappedBranch<'a>>>,
        right: Box<CappedBranch<'a>>,
    },
    Project {
        inner: Box<CappedPuller<'a>>,
        /// None = `SELECT *` 占位（不裁剪）
        keep: Option<Vec<&'a str>>,
    },
    Distinct {
        inner: Box<CappedPuller<'a>>,
        seen: HashSet<Vec<(String, Term)>>,
        pending: std::collections::VecDeque<Bindings>,
    },
    Reduced {
        inner: Box<CappedPuller<'a>>,
    },
    Filter {
        inner: Box<CappedPuller<'a>>,
        expr: &'a Expr,
        graph: &'a GraphName,
        pending: std::collections::VecDeque<Bindings>,
    },
    Extend {
        inner: Box<CappedPuller<'a>>,
        var: &'a Variable,
        expr: &'a Expr,
        graph: &'a GraphName,
    },
}

impl<'a> CappedPuller<'a> {
    /// 构建拉取器树（不支持的形态 → None）。chunk_hint = 消费面需求量
    /// （驱动扫描起始块）。
    fn build(op: &'a PhysicalOp, chunk_hint: usize, depth: usize) -> Option<CappedPuller<'a>> {
        if depth >= MAX_EXEC_DEPTH {
            return None; // 深度超限走常规路径（其检查点兜底）
        }
        match op {
            PhysicalOp::Empty => Some(CappedPuller::Empty { consumed: false }),
            PhysicalOp::Values { vars, rows } => Some(CappedPuller::Values { vars, rows, pos: 0 }),
            PhysicalOp::IndexScan { pattern, graph } => Some(CappedPuller::Scan {
                pattern,
                graph,
                emitted: 0,
                chunk: chunk_hint.max(64),
                buf: Vec::new().into_iter(),
                exhausted: false,
            }),
            PhysicalOp::IndexRangeScan {
                pattern,
                graph,
                target_var: _,
                constraints,
                residual,
                filter_graph,
            } => Some(CappedPuller::IndexRange {
                source_op: op,
                pattern,
                graph,
                constraints,
                residual: residual.as_ref(),
                filter_graph,
                order_desc: None,
                state: Box::new(RangePullState::Uninit),
            }),
            PhysicalOp::OrderBy { input, conditions } => {
                if conditions.len() == 1 {
                    if let Expr::Variable(v) = &conditions[0].0 {
                        let asc = conditions[0].1;
                        match input.as_ref() {
                            PhysicalOp::IndexScan { pattern, graph } => {
                                if eligible_single_pred_object_scan(pattern)
                                    .is_some_and(|(_, o_var)| o_var == v.0)
                                {
                                    return Some(CappedPuller::IndexRange {
                                        source_op: op,
                                        pattern,
                                        graph,
                                        constraints: &[],
                                        residual: None,
                                        filter_graph: graph,
                                        order_desc: Some(!asc),
                                        state: Box::new(RangePullState::Uninit),
                                    });
                                }
                            }
                            PhysicalOp::IndexRangeScan {
                                pattern,
                                graph,
                                target_var,
                                constraints,
                                residual,
                                filter_graph,
                            } if target_var == &v.0
                                && eligible_single_pred_object_scan(pattern)
                                    .is_some_and(|(_, o_var)| o_var == v.0) =>
                            {
                                return Some(CappedPuller::IndexRange {
                                    source_op: op,
                                    pattern,
                                    graph,
                                    constraints,
                                    residual: residual.as_ref(),
                                    filter_graph,
                                    order_desc: Some(!asc),
                                    state: Box::new(RangePullState::Uninit),
                                });
                            }
                            _ => {}
                        }
                    }
                }
                None
            }
            PhysicalOp::Join {
                left,
                right,
                algorithm,
            } => {
                if matches!(left.as_ref(), PhysicalOp::Empty) {
                    return CappedPuller::build(right, chunk_hint, depth + 1);
                }
                // 仅 IndexNestedLoop + (IndexScan | 可探查 Union 叶子) 右支
                let join::JoinAlgorithm::IndexNestedLoop { keys } = algorithm else {
                    return None;
                };
                if let PhysicalOp::IndexScan {
                    pattern: rpattern,
                    graph: rgraph,
                } = right.as_ref()
                {
                    return Some(CappedPuller::Join {
                        left: Box::new(CappedPuller::build(left, chunk_hint, depth + 1)?),
                        rpattern,
                        rgraph,
                        probe: None,
                        left_buf: std::collections::VecDeque::new(),
                        pending: std::collections::VecDeque::new(),
                        active_cursor: None,
                        exhausted: false,
                    });
                }
                if let Some(branches) = join::collect_probeable_union_scans(right.as_ref(), keys) {
                    return Some(CappedPuller::JoinUnion {
                        left: Box::new(CappedPuller::build(left, chunk_hint, depth + 1)?),
                        branches,
                        probes: None,
                        left_buf: std::collections::VecDeque::new(),
                        pending: std::collections::VecDeque::new(),
                        active_union: None,
                        exhausted: false,
                    });
                }
                None
            }
            PhysicalOp::LeftJoin {
                left,
                right,
                expr,
                graph,
            } => {
                if let PhysicalOp::IndexScan {
                    pattern: rpattern,
                    graph: rgraph,
                } = right.as_ref()
                {
                    return Some(CappedPuller::LeftJoin {
                        left: Box::new(CappedPuller::build(left, chunk_hint, depth + 1)?),
                        rpattern,
                        rgraph,
                        expr: expr.as_ref(),
                        lgraph: graph,
                        probe: None,
                        left_buf: std::collections::VecDeque::new(),
                        pending: std::collections::VecDeque::new(),
                        active_cursor: None,
                        exhausted: false,
                    });
                }
                None
            }
            PhysicalOp::Union(l, r) => Some(CappedPuller::Union {
                left: Some(Box::new(CappedBranch::build(l, chunk_hint, depth + 1))),
                right: Box::new(CappedBranch::build(r, chunk_hint, depth + 1)),
            }),
            PhysicalOp::Project { input, projection } => {
                // `SELECT *` 占位：不裁剪
                if projection.iter().any(|v| v.0 == "*") {
                    return Some(CappedPuller::Project {
                        inner: Box::new(CappedPuller::build(input, chunk_hint, depth + 1)?),
                        keep: None,
                    });
                }
                Some(CappedPuller::Project {
                    inner: Box::new(CappedPuller::build(input, chunk_hint, depth + 1)?),
                    keep: Some(projection.iter().map(|v| v.0.as_str()).collect()),
                })
            }
            PhysicalOp::Distinct(inner) => Some(CappedPuller::Distinct {
                inner: Box::new(CappedPuller::build(inner, chunk_hint, depth + 1)?),
                seen: HashSet::new(),
                pending: std::collections::VecDeque::new(),
            }),
            PhysicalOp::Reduced(inner) => Some(CappedPuller::Reduced {
                inner: Box::new(CappedPuller::build(inner, chunk_hint, depth + 1)?),
            }),
            PhysicalOp::Filter { input, expr, graph } => Some(CappedPuller::Filter {
                inner: Box::new(CappedPuller::build(input, chunk_hint, depth + 1)?),
                expr,
                graph,
                pending: std::collections::VecDeque::new(),
            }),
            PhysicalOp::Extend {
                input,
                var,
                expr,
                graph,
            } => Some(CappedPuller::Extend {
                inner: Box::new(CappedPuller::build(input, chunk_hint, depth + 1)?),
                var,
                expr,
                graph,
            }),
            _ => None,
        }
    }

    /// 拉取至多 k 行（阻塞至 k 行或流尽）。
    fn pull<G: Graph>(
        &mut self,
        ctx: &ExecCtx<'_, G>,
        k: usize,
        depth: usize,
    ) -> Result<Vec<Bindings>, ExprError> {
        if depth >= MAX_EXEC_DEPTH {
            return Err(ExprError::Value(format!(
                "execution depth exceeds limit {MAX_EXEC_DEPTH} (capped stream)"
            )));
        }
        ctx.tick_checkpoint()?;
        match self {
            CappedPuller::Empty { consumed } => {
                if *consumed || k == 0 {
                    Ok(Vec::new())
                } else {
                    *consumed = true;
                    ctx.row_checkpoint()?;
                    Ok(vec![Bindings::new()])
                }
            }
            CappedPuller::Values { vars, rows, pos } => {
                let take_n = k.min(rows.len().saturating_sub(*pos));
                let mut out = Vec::with_capacity(take_n);
                for row_vals in &rows[*pos..*pos + take_n] {
                    ctx.tick_checkpoint()?;
                    ctx.row_checkpoint()?;
                    let mut b = HashMap::new();
                    for (v, val) in vars.iter().zip(row_vals.iter()) {
                        if let Some(t) = val {
                            b.insert(v.0.clone(), t.clone());
                        }
                    }
                    out.push(b);
                }
                *pos += take_n;
                Ok(out)
            }
            CappedPuller::Scan {
                pattern,
                graph,
                emitted,
                chunk,
                buf,
                exhausted,
            } => {
                let mut out = Vec::new();
                loop {
                    for row in buf.by_ref() {
                        out.push(row);
                        if out.len() >= k {
                            return Ok(out);
                        }
                    }
                    if *exhausted {
                        return Ok(out);
                    }
                    // 分块重拉：物化 [0, emitted+chunk)，跳过前 emitted 行
                    let rows = execute_scan(pattern, graph, ctx, None, Some(*emitted + *chunk))?;
                    let took = rows.len().saturating_sub(*emitted);
                    *emitted += took;
                    *chunk = chunk.saturating_mul(2);
                    let skip = rows.len() - took;
                    *buf = rows.into_iter().skip(skip).collect::<Vec<_>>().into_iter();
                    if took == 0 {
                        *exhausted = true;
                        return Ok(out);
                    }
                }
            }
            CappedPuller::IndexRange {
                source_op,
                pattern,
                graph,
                constraints,
                residual,
                filter_graph,
                order_desc,
                state,
            } => {
                if k == 0 {
                    return Ok(Vec::new());
                }
                let mut out = Vec::with_capacity(k.min(1024));
                loop {
                    match state.as_mut() {
                        RangePullState::Exhausted => return Ok(out),
                        RangePullState::Fallback(iter) => {
                            for row in iter.by_ref() {
                                out.push(row);
                                if out.len() >= k {
                                    return Ok(out);
                                }
                            }
                            **state = RangePullState::Exhausted;
                            return Ok(out);
                        }
                        RangePullState::Streaming { stream, segments } => {
                            let fctx = ctx.with_active_graph(filter_graph);
                            loop {
                                match stream.next_pair()? {
                                    Some((s_id, o_id)) => {
                                        ctx.tick_checkpoint()?;
                                        let Some(o_term) = ctx
                                            .graph
                                            .decode_term_id(o_id)
                                            .map_err(ExprError::from_storage)?
                                        else {
                                            return Err(ExprError::Storage(format!(
                                                "missing decoded object TermId {o_id:#x} during CappedPuller::IndexRange"
                                            )));
                                        };
                                        let Some(s_term) = ctx
                                            .graph
                                            .decode_term_id(s_id)
                                            .map_err(ExprError::from_storage)?
                                        else {
                                            return Err(ExprError::Storage(format!(
                                                "missing decoded subject TermId {s_id:#x} during CappedPuller::IndexRange"
                                            )));
                                        };
                                        let mut row: Bindings = HashMap::with_capacity(2);
                                        if !bind_pat_owned(&pattern.s, s_term, &mut row, None) {
                                            continue;
                                        }
                                        if !bind_pat_owned(&pattern.o, o_term, &mut row, None) {
                                            continue;
                                        }
                                        if !segments.is_in_inner(o_id) {
                                            let mut ok = true;
                                            for c in *constraints {
                                                if !eval_filter(&c.expr, &row, &fctx)? {
                                                    ok = false;
                                                    break;
                                                }
                                            }
                                            if !ok {
                                                continue;
                                            }
                                        }
                                        if let Some(res) = *residual {
                                            if !eval_filter(res, &row, &fctx)? {
                                                continue;
                                            }
                                        }
                                        ctx.row_checkpoint()?;
                                        out.push(row);
                                        if out.len() >= k {
                                            return Ok(out);
                                        }
                                    }
                                    None => {
                                        ctx.check_graph_error()?;
                                        **state = RangePullState::Exhausted;
                                        return Ok(out);
                                    }
                                }
                            }
                        }
                        RangePullState::Uninit => {
                            let enter_fallback =
                                |st: &mut Box<RangePullState>| -> Result<(), ExprError> {
                                    let rows =
                                        execute_inner_tracked(source_op, ctx, depth + 1, None)?
                                            .rows;
                                    **st = RangePullState::Fallback(rows.into_iter());
                                    Ok(())
                                };
                            if !ctx.graph.supports_inline_ordered_scalars() {
                                enter_fallback(state)?;
                                continue;
                            }
                            let PredicatePat::Iri(pred_iri) = &pattern.p else {
                                enter_fallback(state)?;
                                continue;
                            };
                            let g_opt = match ctx.concrete_target_graph(graph) {
                                ConcreteGraph::Single(g_opt) => g_opt,
                                ConcreteGraph::Empty => {
                                    ctx.check_graph_error()?;
                                    **state = RangePullState::Exhausted;
                                    continue;
                                }
                                ConcreteGraph::Complex => {
                                    enter_fallback(state)?;
                                    continue;
                                }
                            };
                            let (g_id, p_ord) = match ctx
                                .graph
                                .resolve_graph_pred_ids(g_opt, &NamedNode::new(pred_iri.as_str()))
                            {
                                rena_storage::ResolvedGraphPred::Found(g_id, p_ord) => {
                                    (g_id, p_ord)
                                }
                                rena_storage::ResolvedGraphPred::NotFound => {
                                    ctx.check_graph_error()?;
                                    **state = RangePullState::Exhausted;
                                    continue;
                                }
                                rena_storage::ResolvedGraphPred::Unsupported => {
                                    enter_fallback(state)?;
                                    continue;
                                }
                            };
                            let Some(tags) = ctx.graph.inspect_pred_object_tags(g_id, p_ord) else {
                                ctx.check_graph_error()?;
                                enter_fallback(state)?;
                                continue;
                            };
                            if tags.is_empty() {
                                ctx.check_graph_error()?;
                                **state = RangePullState::Exhausted;
                                continue;
                            }
                            if order_desc.is_some() && !tags.inline_order_whitelisted() {
                                enter_fallback(state)?;
                                continue;
                            }
                            let segments = if constraints.is_empty() {
                                crate::exec::range_pushdown::compile_constraints(&[], tags)
                            } else {
                                crate::exec::range_pushdown::compile_constraints(constraints, tags)
                            };
                            if segments.outer.is_empty() {
                                ctx.check_graph_error()?;
                                **state = RangePullState::Exhausted;
                                continue;
                            }
                            let desc = order_desc.unwrap_or(false);
                            let Some(stream) = OrderedRangeStream::open(
                                ctx.graph,
                                g_id,
                                p_ord,
                                &segments.outer,
                                tags,
                                desc,
                                order_desc.is_some(),
                            )?
                            else {
                                ctx.check_graph_error()?;
                                enter_fallback(state)?;
                                continue;
                            };
                            **state = RangePullState::Streaming { stream, segments };
                        }
                    }
                }
            }
            CappedPuller::Join {
                left,
                rpattern,
                rgraph,
                probe,
                left_buf,
                pending,
                active_cursor,
                exhausted,
            } => {
                if k == 0 {
                    return Ok(Vec::new());
                }
                let resolved_probe =
                    probe.get_or_insert_with(|| prepare_direct_scan_probe(rpattern, rgraph, ctx));
                if matches!(resolved_probe, PreparedRightProbe::Empty) {
                    ctx.check_graph_error()?;
                    *exhausted = true;
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                loop {
                    while let Some(row) = pending.pop_front() {
                        out.push(row);
                        if out.len() >= k {
                            return Ok(out);
                        }
                    }
                    if let Some(st) = active_cursor.take() {
                        let (_status, next_st) =
                            pull_from_active_cursor(st, false, None, ctx, &mut out, k)?;
                        *active_cursor = next_st;
                        if out.len() >= k {
                            return Ok(out);
                        }
                    }
                    let lrow = if let Some(r) = left_buf.pop_front() {
                        r
                    } else {
                        if *exhausted {
                            return Ok(out);
                        }
                        let batch = (k - out.len()).clamp(1, 64);
                        let lrows = left.pull(ctx, batch, depth + 1)?;
                        if lrows.is_empty() {
                            *exhausted = true;
                            return Ok(out);
                        }
                        if lrows.len() < batch {
                            *exhausted = true;
                        }
                        left_buf.extend(lrows);
                        left_buf.pop_front().expect("non-empty lrows")
                    };
                    ctx.tick_checkpoint()?;
                    if let Some(bc) = try_open_branch_cursor(&lrow, resolved_probe, ctx) {
                        *active_cursor = Some(ActiveRightCursorState {
                            left_row: lrow,
                            bc,
                            matched_any: false,
                        });
                        continue;
                    }
                    ctx.check_graph_error()?;
                    let mut lrow_slot = Some(join::LeftRow::Owned(lrow));
                    if resolved_probe.is_ready()
                        && physical_try_probe_wrapper(
                            &mut lrow_slot,
                            resolved_probe,
                            ctx,
                            |row_to_push| pending.push_back(row_to_push),
                        )?
                    {
                        continue;
                    }
                    let lrow = lrow_slot.expect("unconsumed fallback row").into_bindings();
                    let rrows = execute_scan(rpattern, rgraph, ctx, Some(&lrow), None)?;
                    let mut last_match: Option<Bindings> = None;
                    for rrow in rrows {
                        ctx.tick_checkpoint()?;
                        if compatible(&lrow, &rrow) {
                            if let Some(prev) = last_match.replace(rrow) {
                                ctx.row_checkpoint()?;
                                let mut merged = lrow.clone();
                                for (kk, v) in prev {
                                    merged.entry(kk).or_insert(v);
                                }
                                pending.push_back(merged);
                            }
                        }
                    }
                    if let Some(final_r) = last_match {
                        ctx.row_checkpoint()?;
                        let mut merged = lrow;
                        for (kk, v) in final_r {
                            merged.entry(kk).or_insert(v);
                        }
                        pending.push_back(merged);
                    }
                }
            }
            CappedPuller::LeftJoin {
                left,
                rpattern,
                rgraph,
                expr,
                lgraph,
                probe,
                left_buf,
                pending,
                active_cursor,
                exhausted,
            } => {
                if k == 0 {
                    return Ok(Vec::new());
                }
                let lj_ctx = ctx.with_active_graph(lgraph);
                let resolved_probe =
                    probe.get_or_insert_with(|| prepare_direct_scan_probe(rpattern, rgraph, ctx));
                if matches!(resolved_probe, PreparedRightProbe::Empty) {
                    ctx.check_graph_error()?;
                    let mut out = left.pull(ctx, k, depth + 1)?;
                    if out.len() < k {
                        *exhausted = true;
                    }
                    for _ in &out {
                        ctx.tick_checkpoint()?;
                    }
                    let _ = &mut out;
                    return Ok(out);
                }
                let mut out = Vec::new();
                loop {
                    while let Some(row) = pending.pop_front() {
                        out.push(row);
                        if out.len() >= k {
                            return Ok(out);
                        }
                    }
                    if let Some(st) = active_cursor.take() {
                        let filter_opt = expr.map(|e| (e, &lj_ctx));
                        let (_status, next_st) =
                            pull_from_active_cursor(st, true, filter_opt, ctx, &mut out, k)?;
                        *active_cursor = next_st;
                        if out.len() >= k {
                            return Ok(out);
                        }
                    }
                    let lrow = if let Some(r) = left_buf.pop_front() {
                        r
                    } else {
                        if *exhausted {
                            return Ok(out);
                        }
                        let batch = (k - out.len()).clamp(1, 64);
                        let lrows = left.pull(ctx, batch, depth + 1)?;
                        if lrows.is_empty() {
                            *exhausted = true;
                            return Ok(out);
                        }
                        if lrows.len() < batch {
                            *exhausted = true;
                        }
                        left_buf.extend(lrows);
                        left_buf.pop_front().expect("non-empty lrows")
                    };
                    ctx.tick_checkpoint()?;
                    if let Some(bc) = try_open_branch_cursor(&lrow, resolved_probe, ctx) {
                        *active_cursor = Some(ActiveRightCursorState {
                            left_row: lrow,
                            bc,
                            matched_any: false,
                        });
                        continue;
                    }
                    ctx.check_graph_error()?;
                    if expr.is_none() && resolved_probe.is_ready() {
                        let mut lrow_slot = Some(join::LeftRow::Owned(lrow));
                        if try_probe_direct_row(
                            &mut lrow_slot,
                            resolved_probe,
                            true,
                            ctx,
                            |row_to_push| pending.push_back(row_to_push),
                        )? {
                            continue;
                        }
                        let lrow_unconsumed =
                            lrow_slot.expect("unconsumed fallback row").into_bindings();
                        let rrows =
                            execute_scan(rpattern, rgraph, ctx, Some(&lrow_unconsumed), None)?;
                        let mut last_match: Option<Bindings> = None;
                        for rrow in rrows {
                            ctx.tick_checkpoint()?;
                            if compatible(&lrow_unconsumed, &rrow) {
                                if let Some(prev) = last_match.replace(rrow) {
                                    ctx.row_checkpoint()?;
                                    let mut merged = lrow_unconsumed.clone();
                                    for (kk, v) in prev {
                                        merged.entry(kk).or_insert(v);
                                    }
                                    pending.push_back(merged);
                                }
                            }
                        }
                        ctx.row_checkpoint()?;
                        match last_match {
                            Some(final_r) => {
                                let mut merged = lrow_unconsumed;
                                for (kk, v) in final_r {
                                    merged.entry(kk).or_insert(v);
                                }
                                pending.push_back(merged);
                            }
                            None => pending.push_back(lrow_unconsumed),
                        }
                        continue;
                    }
                    let rrows = execute_scan(rpattern, rgraph, ctx, Some(&lrow), None)?;
                    let mut matched_any = false;
                    let mut last_match: Option<Bindings> = None;
                    for rrow in rrows {
                        ctx.tick_checkpoint()?;
                        if compatible(&lrow, &rrow) {
                            let mut merged = lrow.clone();
                            for (kk, v) in rrow {
                                merged.entry(kk).or_insert(v);
                            }
                            if let Some(cond) = expr {
                                if !eval_filter(cond, &merged, &lj_ctx)? {
                                    continue;
                                }
                            }
                            matched_any = true;
                            if let Some(prev) = last_match.replace(merged) {
                                ctx.row_checkpoint()?;
                                pending.push_back(prev);
                            }
                        }
                    }
                    ctx.row_checkpoint()?;
                    match last_match {
                        Some(final_m) => pending.push_back(final_m),
                        None if !matched_any => pending.push_back(lrow),
                        None => {}
                    }
                }
            }
            CappedPuller::JoinUnion {
                left,
                branches,
                probes,
                left_buf,
                pending,
                active_union,
                exhausted,
            } => {
                if k == 0 {
                    return Ok(Vec::new());
                }
                let resolved_probes = probes.get_or_insert_with(|| {
                    branches
                        .iter()
                        .map(|&(pat, g)| prepare_direct_scan_probe(pat, g, ctx))
                        .collect()
                });
                if resolved_probes
                    .iter()
                    .all(|p| matches!(p, PreparedRightProbe::Empty))
                {
                    ctx.check_graph_error()?;
                    *exhausted = true;
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                loop {
                    while let Some(row) = pending.pop_front() {
                        out.push(row);
                        if out.len() >= k {
                            return Ok(out);
                        }
                    }
                    if let Some(mut st) = active_union.take() {
                        while st.branch_idx < branches.len() {
                            if let Some(bc) = st.cursor.take() {
                                let (status, next_st) = pull_from_active_cursor(
                                    ActiveRightCursorState {
                                        left_row: st.left_row,
                                        bc,
                                        matched_any: false,
                                    },
                                    false,
                                    None,
                                    ctx,
                                    &mut out,
                                    k,
                                )?;
                                match next_st {
                                    Some(rem) => {
                                        st.left_row = rem.left_row;
                                        st.cursor = Some(rem.bc);
                                        *active_union = Some(st);
                                        return Ok(out);
                                    }
                                    None => {
                                        let CursorPullStatus::Finished { left_row, .. } = status
                                        else {
                                            unreachable!("pull_from_active_cursor exhausted");
                                        };
                                        st.left_row = left_row;
                                        st.branch_idx += 1;
                                        continue;
                                    }
                                }
                            }
                            let (pat, graph) = branches[st.branch_idx];
                            let probe = &resolved_probes[st.branch_idx];
                            ctx.tick_checkpoint()?;
                            if matches!(probe, PreparedRightProbe::Empty) {
                                ctx.check_graph_error()?;
                                st.branch_idx += 1;
                                continue;
                            }
                            if let Some(bc) = try_open_branch_cursor(&st.left_row, probe, ctx) {
                                st.cursor = Some(bc);
                                continue;
                            }
                            let mut probed_ok = false;
                            if probe.is_ready() {
                                let mut slot = Some(join::LeftRow::Borrowed(&st.left_row));
                                probed_ok = physical_try_probe_wrapper(
                                    &mut slot,
                                    probe,
                                    ctx,
                                    |row_to_push| pending.push_back(row_to_push),
                                )?;
                            }
                            if !probed_ok {
                                let rrows =
                                    execute_scan(pat, graph, ctx, Some(&st.left_row), None)?;
                                for rrow in rrows {
                                    ctx.tick_checkpoint()?;
                                    if compatible(&st.left_row, &rrow) {
                                        ctx.row_checkpoint()?;
                                        let mut merged = st.left_row.clone();
                                        for (kk, v) in rrow {
                                            merged.entry(kk).or_insert(v);
                                        }
                                        pending.push_back(merged);
                                    }
                                }
                            }
                            st.branch_idx += 1;
                            while let Some(row) = pending.pop_front() {
                                out.push(row);
                                if out.len() >= k {
                                    if st.branch_idx < branches.len() {
                                        *active_union = Some(st);
                                    }
                                    return Ok(out);
                                }
                            }
                        }
                        continue;
                    }
                    let lrow = if let Some(r) = left_buf.pop_front() {
                        r
                    } else {
                        if *exhausted {
                            return Ok(out);
                        }
                        let batch = (k - out.len()).clamp(1, 64);
                        let lrows = left.pull(ctx, batch, depth + 1)?;
                        if lrows.is_empty() {
                            *exhausted = true;
                            return Ok(out);
                        }
                        if lrows.len() < batch {
                            *exhausted = true;
                        }
                        left_buf.extend(lrows);
                        left_buf.pop_front().expect("non-empty lrows")
                    };
                    *active_union = Some(ActiveJoinUnionState {
                        left_row: lrow,
                        branch_idx: 0,
                        cursor: None,
                    });
                }
            }
            CappedPuller::Union { left, right } => {
                let mut out = Vec::new();
                if let Some(l) = left {
                    // pull 合同保证返回 k 行或耗尽，不足 k 时直接切换右支（免冗余 usize::MAX/2 重拉）
                    out = l.pull(ctx, k, depth + 1)?;
                    if out.len() >= k {
                        return Ok(out);
                    }
                    *left = None;
                }
                let deficit = k - out.len();
                let mut rrows = right.pull(ctx, deficit, depth + 1)?;
                out.append(&mut rrows);
                Ok(out)
            }
            CappedPuller::Project { inner, keep } => {
                let mut rows = inner.pull(ctx, k, depth + 1)?;
                if let Some(keep) = keep {
                    let keep_set: std::collections::HashSet<&str> = keep.iter().copied().collect();
                    for row in rows.iter_mut() {
                        row.retain(|kk, _| keep_set.contains(kk.as_str()));
                    }
                }
                Ok(rows)
            }
            CappedPuller::Distinct {
                inner,
                seen,
                pending,
            } => {
                let mut out = Vec::new();
                while let Some(row) = pending.pop_front() {
                    out.push(row);
                    if out.len() >= k {
                        return Ok(out);
                    }
                }
                while out.len() < k {
                    let batch = inner.pull(ctx, k - out.len(), depth + 1)?;
                    if batch.is_empty() {
                        break;
                    }
                    for row in batch {
                        ctx.tick_checkpoint()?;
                        if seen.insert(bindings_key(&row)) {
                            if out.len() < k {
                                out.push(row);
                            } else {
                                pending.push_back(row);
                            }
                        }
                    }
                }
                Ok(out)
            }
            CappedPuller::Reduced { inner } => inner.pull(ctx, k, depth + 1),
            CappedPuller::Filter {
                inner,
                expr,
                graph,
                pending,
            } => {
                let fctx = ctx.with_active_graph(graph);
                let mut out = Vec::new();
                while out.len() < k {
                    if let Some(row) = pending.pop_front() {
                        ctx.tick_checkpoint()?;
                        if eval_filter(expr, &row, &fctx)? {
                            out.push(row);
                        }
                        continue;
                    }
                    let rows = inner.pull(ctx, k - out.len(), depth + 1)?;
                    if rows.is_empty() {
                        return Ok(out);
                    }
                    pending.extend(rows);
                }
                Ok(out)
            }
            CappedPuller::Extend {
                inner,
                var,
                expr,
                graph,
            } => {
                let ectx = ctx.with_active_graph(graph);
                let mut rows = inner.pull(ctx, k, depth + 1)?;
                for row in &mut rows {
                    ctx.tick_checkpoint()?;
                    match eval_expr(expr, row, &ectx) {
                        Ok(t) => {
                            row.insert(var.0.clone(), t);
                        }
                        Err(e) if e.is_static() => return Err(e),
                        Err(_) => {}
                    }
                }
                Ok(rows)
            }
        }
    }
}

/// 批 BK（ADR-BK1）：Slice(n) 流式特化入口——构建拉取器树并拉前 n 行。
/// 形态不支持 → None 回退常规路径。
fn execute_capped_chain<G: Graph>(
    op: &PhysicalOp,
    n: usize,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Option<Result<Vec<Bindings>, ExprError>> {
    let mut puller = CappedPuller::build(op, n, depth)?;
    Some(puller.pull(ctx, n, depth))
}

/// 脊柱底（非脊柱算子）执行：原 execute 其余臂（递归有界——组嵌套/子查询
/// parser MAX_PARSE_DEPTH=128 封顶；EXISTS 重入每级深度重启，同限额封顶）。
/// row_cap（ADR-Q2-5）：Project/Reduced/BackfillGraphVar 透传、Values/IndexScan
/// 应用截断、Slice 换算 start+n 取 min 下行；OrderBy/Group/Distinct/PathScan/
/// Service 阻断（None）
fn execute_leaf_tracked<G: Graph>(
    op: &PhysicalOp,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
    row_cap: Option<usize>,
) -> Result<TrackedRows, ExprError> {
    match op {
        PhysicalOp::IndexScan { pattern, graph } => {
            execute_scan_guarded(pattern, graph, ctx, None, row_cap)
        }
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            target_var: _,
            constraints,
            residual,
            filter_graph,
        } => execute_range_scan_guarded(
            pattern,
            graph,
            constraints,
            residual.as_ref(),
            filter_graph,
            ctx,
            None,
            row_cap,
        ),
        PhysicalOp::KnnScan {
            node_var,
            query_vec,
            k,
            graph,
            field,
        } => tracked_from_rows(execute_knn_scan(node_var, query_vec, *k, graph, field, ctx)),
        PhysicalOp::KnnAnnScan {
            node_var,
            query_vec,
            k,
            ef,
            graph,
            field,
        } => tracked_from_rows(execute_knn_ann_scan(
            node_var, query_vec, *k, *ef, graph, field, ctx,
        )),
        PhysicalOp::PprScan {
            node_var,
            seeds,
            seed_var,
            damping,
            preds,
            graph,
        } => {
            if seed_var.is_some() {
                Ok(TrackedRows::untracked(Vec::new()))
            } else {
                tracked_from_rows(execute_ppr_scan(
                    node_var,
                    seeds,
                    *damping,
                    preds.as_deref(),
                    graph,
                    ctx,
                ))
            }
        }
        PhysicalOp::PprPipe {
            input,
            node_var,
            seed_var,
            damping,
            preds,
            graph,
        } => execute_ppr_pipe_tracked(
            input,
            node_var,
            seed_var,
            *damping,
            preds.as_deref(),
            graph,
            ctx,
            depth,
        ),
        PhysicalOp::ScoreScan {
            node_var,
            model,
            graph,
        } => tracked_from_rows(execute_score_scan(node_var, model, graph, ctx)?),
        PhysicalOp::BestCandidateScan {
            node_var,
            subject,
            predicate,
            graph,
        } => tracked_from_rows(execute_best_candidate_scan(
            node_var, subject, predicate, graph, ctx,
        )),
        // 批 AZ（ADR-AZ2）：row_cap 阻断口径（None）——被替代的 Join 帧本就
        // cap=None（减产算子不享下推白名单）
        PhysicalOp::ScorePipe {
            input,
            node_var,
            model,
            graph,
        } => execute_score_pipe_tracked(input, node_var, model, graph, ctx, depth),
        PhysicalOp::Values { vars, rows } => {
            let mut mem = MemoryScopeGuard::new();
            let track = mem.has_lease();
            let mut out = Vec::new();
            for row in rows.iter().take(row_cap.unwrap_or(usize::MAX)) {
                let mut b = HashMap::new();
                for (v, val) in vars.iter().zip(row.iter()) {
                    if let Some(t) = val {
                        b.insert(v.0.clone(), t.clone());
                    }
                }
                if track {
                    mem.charge(estimate_bindings_bytes(&b))?;
                }
                out.push(b);
            }
            mem.flush_pending()?;
            Ok(TrackedRows::new(out, mem))
        }
        PhysicalOp::Project { input, projection } => {
            // `SELECT *` 占位投影：不做列裁剪（子查询 `SELECT *` 经 Project 落地）
            if projection.iter().any(|v| v.0 == "*") {
                return execute_inner_tracked(input, ctx, depth + 1, row_cap);
            }
            let keep: HashSet<&str> = projection.iter().map(|v| v.0.as_str()).collect();
            let mut tracked = execute_inner_tracked(input, ctx, depth + 1, row_cap)?;
            for row in &mut tracked.rows {
                row.retain(|k, _| keep.contains(k.as_str()));
            }
            if tracked.mem.has_lease() {
                let target = estimate_rows_bytes(&tracked.rows);
                tracked.mem.adjust_to(target)?;
            }
            Ok(tracked)
        }
        PhysicalOp::Distinct(input) => {
            // HashMap 本身无 Hash：以按键排序的 (k, v) 序列为去重键
            let in_tracked = execute_inner_tracked(input, ctx, depth + 1, None)?;
            let TrackedRows { rows, mut mem } = in_tracked;
            let track = mem.has_lease();
            let in_covered = track && mem.total_accounted() > 0;
            let mut extra_mem = MemoryScopeGuard::new();
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for row in rows {
                ctx.tick_checkpoint()?;
                let key = bindings_key(&row);
                if seen.insert(key) {
                    if track {
                        let rb = estimate_bindings_bytes(&row);
                        if in_covered {
                            extra_mem.charge(32)?;
                        } else {
                            extra_mem.charge(rb.saturating_mul(2))?;
                        }
                    }
                    out.push(row);
                    if let Some(cap) = row_cap {
                        if out.len() >= cap {
                            break;
                        }
                    }
                }
            }
            drop(seen);
            drop(extra_mem);
            if track {
                mem.adjust_to(estimate_rows_bytes(&out))?;
            }
            Ok(TrackedRows::new(out, mem))
        }
        PhysicalOp::Reduced(input) => execute_inner_tracked(input, ctx, depth + 1, row_cap), // v1 REDUCED 不去重（规范允许）
        PhysicalOp::OrderBy { input, conditions } => {
            if let Some(fast) = try_execute_orderby_inline_tracked(input, conditions, ctx)? {
                return Ok(fast);
            }
            // 排序键预计算（值类型错误 → None 排前，与既有 Option 语义一致；
            // UnknownFunction/GlobalMemoryExhausted/Storage 查询级错误传播）
            let in_tracked = execute_inner_tracked(input, ctx, depth + 1, None)?;
            let TrackedRows { rows, mut mem } = in_tracked;
            let track = mem.has_lease();
            let in_covered = track && mem.total_accounted() > 0;
            let mut sort_mem = MemoryScopeGuard::new();
            let mut keyed: Vec<(Bindings, Vec<Option<Term>>)> = Vec::new();
            for row in rows {
                ctx.tick_checkpoint()?;
                let mut keys = Vec::with_capacity(conditions.len());
                let mut key_bytes = 0u64;
                for (e, _asc) in conditions {
                    let k = order_key(e, &row, ctx)?;
                    if let Some(ref t) = k {
                        key_bytes =
                            key_bytes.saturating_add(crate::exec::guard::estimate_term_bytes(t));
                    }
                    keys.push(k);
                }
                if track {
                    let delta = if in_covered {
                        key_bytes.saturating_add(32)
                    } else {
                        estimate_bindings_bytes(&row)
                            .saturating_add(key_bytes)
                            .saturating_add(32)
                    };
                    sort_mem.charge(delta)?;
                }
                keyed.push((row, keys));
            }
            keyed.sort_by(|a, b| {
                for ((_, asc), (ka, kb)) in conditions.iter().zip(a.1.iter().zip(b.1.iter())) {
                    // 批 Q1b T3：规范序比较器（类秩 bnode<iri<literal<triple +
                    // 成员递归——order-1/2 锚；旧 Option<Term> 派生序 iri<bnode
                    // 违规范）
                    let ord = sparql_order_cmp(ka, kb);
                    if ord != std::cmp::Ordering::Equal {
                        return if *asc { ord } else { ord.reverse() };
                    }
                }
                std::cmp::Ordering::Equal
            });
            let out: Vec<Bindings> = keyed.into_iter().map(|(row, _)| row).collect();
            drop(sort_mem);
            if track {
                mem.adjust_to(estimate_rows_bytes(&out))?;
            }
            Ok(TrackedRows::new(out, mem))
        }
        PhysicalOp::Slice {
            input,
            start,
            length,
        } => {
            if let Some(l) = length {
                let need = row_cap.map_or(start.saturating_add(*l), |c| {
                    c.min(start.saturating_add(*l))
                });
                if let Some(res) = execute_capped_chain(input, need, ctx, depth + 1) {
                    let rows = res?;
                    let end = start.saturating_add(*l).min(rows.len());
                    let sliced: Vec<Bindings> = rows
                        .into_iter()
                        .skip(*start)
                        .take(end.saturating_sub(*start))
                        .collect();
                    return tracked_from_rows(sliced);
                }
            }
            let child_cap = match length {
                Some(l) => Some(row_cap.map_or(start.saturating_add(*l), |c| {
                    c.min(start.saturating_add(*l))
                })),
                None => row_cap,
            };
            let mut tracked = execute_inner_tracked(input, ctx, depth + 1, child_cap)?;
            let end = length.map_or(tracked.rows.len(), |l| {
                start.saturating_add(l).min(tracked.rows.len())
            });
            tracked.rows = tracked
                .rows
                .into_iter()
                .skip(*start)
                .take(end.saturating_sub(*start))
                .collect();
            if tracked.mem.has_lease() {
                let target = estimate_rows_bytes(&tracked.rows);
                tracked.mem.adjust_to(target)?;
            }
            Ok(tracked)
        }
        PhysicalOp::Service {
            silent,
            endpoint,
            inner,
        } => tracked_from_rows(service::execute_service(*silent, endpoint, inner, ctx)?),
        // 批 CE-A1（P2 #17）：WCOJ 真 LFTJ 执行（逐变量 leapfrog 交）
        PhysicalOp::Leapfrog {
            atoms,
            var_order,
            graph,
        } => tracked_from_rows(execute_leapfrog(atoms, var_order, graph, ctx, row_cap)?),
        PhysicalOp::PathScan {
            subject,
            path,
            object,
            graph,
        } => tracked_from_rows(crate::exec::path::execute_path(
            subject, path, object, graph, ctx,
        )?),
        PhysicalOp::BackfillGraphVar { input, var, hidden } => {
            // GRAPH 边界图变量回填（批 J T5 评审 M-1）：隐藏变量（Enumerate 扫描
            // 携带的逐图图名）改名回填为外层图变量并移除隐藏变量——
            // §18.2.2.6 eval(GRAPH var(P)) = { μ ∪ {var:i} | i∈D, μ∈eval(P, D[G(i)]) }。
            // 隐藏变量逐图扫描必绑；缺失（理论不可达）防御性保留行不变
            let mut tracked = execute_inner_tracked(input, ctx, depth + 1, row_cap)?;
            for row in &mut tracked.rows {
                if let Some(v) = row.remove(&hidden.0) {
                    row.insert(var.0.clone(), v);
                }
            }
            if tracked.mem.has_lease() {
                let target = estimate_rows_bytes(&tracked.rows);
                tracked.mem.adjust_to(target)?;
            }
            Ok(tracked)
        }
        PhysicalOp::Group {
            input,
            group_vars,
            aggregations,
        } => execute_group_tracked(input, group_vars, aggregations, ctx, depth + 1),
        // A GRAPH boundary keeps named graph existence and identity even without triples.
        PhysicalOp::GraphNames { graph } => {
            // Iterate the same snapshot's registry directly. Only the explicit
            // whitelist needs O(M) auxiliary storage; no candidate Vec or O(N²)
            // membership scan is built before LIMIT/cancellation can take effect.
            graph_enumeration_checkpoint(ctx)?;
            let cap = row_cap.unwrap_or(usize::MAX);
            let mut rows = Vec::new();
            if cap == 0 {
                return Ok(TrackedRows::untracked(rows));
            }
            let selected = if ctx.has_dataset() {
                let mut selected = HashSet::new();
                for name in &ctx.from_named {
                    graph_enumeration_checkpoint(ctx)?;
                    selected.insert(name);
                }
                Some(selected)
            } else {
                None
            };
            if !matches!(
                graph,
                GraphName::Named(_) | GraphName::Variable(_) | GraphName::Enumerate { .. }
            ) {
                return Ok(TrackedRows::untracked(rows));
            }
            for name in ctx.named_graphs {
                // Check the cap before inspecting or allocating the next candidate.
                if rows.len() >= cap {
                    break;
                }
                graph_enumeration_checkpoint(ctx)?;
                if selected.as_ref().is_some_and(|names| !names.contains(name)) {
                    continue;
                }
                if matches!(graph, GraphName::Named(wanted) | GraphName::DefaultSource(wanted) if wanted != name)
                {
                    continue;
                }
                ctx.row_checkpoint()?;
                crate::exec::guard::check_records(ctx.rows_seen.get())?;
                let mut row = HashMap::new();
                if let Some(var) = graph_binding_var(graph) {
                    row.insert(var.0.clone(), Term::NamedNode(name.clone()));
                }
                rows.push(row);
                if matches!(graph, GraphName::Named(_)) {
                    break;
                }
            }
            tracked_from_rows(rows)
        }
        PhysicalOp::ForEachGraph { graph, inner } => {
            graph_enumeration_checkpoint(ctx)?;
            let selected = if ctx.has_dataset() {
                let mut selected = HashSet::new();
                for name in &ctx.from_named {
                    graph_enumeration_checkpoint(ctx)?;
                    selected.insert(name);
                }
                Some(selected)
            } else {
                None
            };
            match graph {
                GraphName::Named(gn) => {
                    let exists = ctx.named_graphs.contains(gn)
                        && selected.as_ref().is_none_or(|names| names.contains(gn));
                    if !exists {
                        return Ok(TrackedRows::untracked(Vec::new()));
                    }
                    let sub_ctx = ctx.with_graph_scope(gn);
                    execute_inner_tracked(inner, &sub_ctx, depth + 1, row_cap)
                }
                GraphName::Variable(v) => {
                    let mut out_mem = MemoryScopeGuard::new();
                    let track = out_mem.has_lease();
                    let mut out = Vec::new();
                    for name in ctx.named_graphs {
                        graph_enumeration_checkpoint(ctx)?;
                        if selected.as_ref().is_some_and(|names| !names.contains(name)) {
                            continue;
                        }
                        let sub_ctx = ctx.with_graph_scope(name);
                        let child = execute_inner_tracked(inner, &sub_ctx, depth + 1, None)?;
                        let gterm = Term::NamedNode(name.clone());
                        let mut early_cap = false;
                        for mut r in child.rows {
                            match r.get(&v.0) {
                                Some(existing) if !term_same_term(existing, &gterm) => continue,
                                None => {
                                    r.insert(v.0.clone(), gterm.clone());
                                }
                                _ => {}
                            }
                            ctx.row_checkpoint()?;
                            crate::exec::guard::check_records(ctx.rows_seen.get())?;
                            out.push(r);
                            if row_cap.is_some_and(|c| out.len() >= c) {
                                early_cap = true;
                                break;
                            }
                        }
                        if track {
                            out_mem.absorb(child.mem)?;
                            out_mem.adjust_to(estimate_rows_bytes(&out))?;
                        } else {
                            drop(child.mem);
                        }
                        if early_cap {
                            return Ok(TrackedRows::new(out, out_mem));
                        }
                    }
                    Ok(TrackedRows::new(out, out_mem))
                }
                _ => execute_inner_tracked(inner, ctx, depth + 1, row_cap),
            }
        }
        // 空组模式 = 单位解（SPARQL 1.1 §18.2.2.4：empty group pattern 产出一条空解，
        // join 恒等元；`ASK { FILTER(2 IN (1,2,3)) }` 类无 BGP 查询依赖此）
        PhysicalOp::Empty => tracked_from_rows(vec![HashMap::new()]),
        // 脊柱六形态不可达（execute_inner_tracked 已展开）；递归等价性防御
        PhysicalOp::Filter { .. }
        | PhysicalOp::Extend { .. }
        | PhysicalOp::Join { .. }
        | PhysicalOp::Union(..)
        | PhysicalOp::Minus { .. }
        | PhysicalOp::LeftJoin { .. }
        | PhysicalOp::SemiJoin { .. }
        | PhysicalOp::AntiJoin { .. } => execute_inner_tracked(op, ctx, depth, row_cap),
    }
}

/// IndexScan 执行：常量/已绑定变量以 Term 下推 `Graph::quads` 过滤条件（§3.2 索引下推）。
/// `bound` 为 IndexNestedLoop 左行——右支扫描时其中已绑定变量原样下推。
/// `cap`（批 Q2 T5 / ADR-Q2-5，Debt #62）：LIMIT 下推行数上界——达界早停
/// （产出截断 = 扫描序前缀，仅经白名单 1:1 算子链抵达，无 ORDER BY 时与
/// 全量物化再切片逐字等值）；join 右支等全量消费点恒 None
/// 批 AD（ADR-AD1）：knn 参数字面量 "v1,v2,...|k" 解析（f64 词法宽松：
/// Rust parse；维度 1+；k ≥ 1）
/// 批 CE Wave 2b（P3 #14 复合向量键）：第三段（可选）= 字段 IRI
///（缺省 = rena:embedding——单字段形态零退化）
fn parse_knn_arg(lex: &str) -> Option<(Vec<f64>, usize, String)> {
    let mut it = lex.split('|');
    let vec_s = it.next()?;
    let k_s = it.next()?;
    let field = it
        .next()
        .map(str::trim)
        .unwrap_or(RENA_EMBEDDING)
        .to_string();
    if it.next().is_some() || field.is_empty() {
        return None; // 超段/空字段拒绝
    }
    let k: usize = k_s.trim().parse().ok()?;
    if k == 0 {
        return None;
    }
    let mut v = Vec::new();
    for c in vec_s.split(',') {
        v.push(c.trim().parse::<f64>().ok()?);
    }
    if v.is_empty() {
        return None;
    }
    Some((v, k, field))
}

/// 批 AD（ADR-AD1）：KnnScan 执行——暴力扫描（rena:embedding 谓语桶）精确
/// top-k（欧氏距离升序；score = xsd:double 词法）；图路由与 IndexScan 同口径
///（Default = default_view_quads / Named = quads_in_graph）。
/// 其一批次 O(N·dim) 基线——HNSW/SPANN 索引属后续批次（台账登记）。
fn execute_knn_scan<G: Graph>(
    node_var: &str,
    query_vec: &[f64],
    k: usize,
    graph: &GraphName,
    field: &str,
    ctx: &ExecCtx<'_, G>,
) -> Vec<Bindings> {
    // 批 CE Wave 2b（P3 #14）：谓语桶 = 字段 IRI（缺省 rena:embedding——
    // 复合向量键 (NodeId, FieldId) 的 FieldId = 承载谓语）
    let emb = NamedNode::new(field);
    let mut hits: Vec<(Term, f64)> = Vec::new();
    let mut consider = |q: &rena_rdf::Quad| {
        if let Term::Literal(l) = &q.o {
            // 向量词法 "f1,f2,..."（simple literal）；维度不齐 = 距离不可比，跳过
            let parts: Option<Vec<f64>> = l
                .lexical
                .split(',')
                .map(|c| c.trim().parse::<f64>().ok())
                .collect();
            if let Some(vec) = parts {
                if vec.len() == query_vec.len() {
                    let dist2: f64 = vec
                        .iter()
                        .zip(query_vec.iter())
                        .map(|(a, b)| (a - b) * (a - b))
                        .sum();
                    hits.push((q.s.clone(), dist2.sqrt()));
                }
            }
        }
    };
    match graph {
        GraphName::Default => {
            for q in ctx.default_view_quads(None, Some(&emb), None) {
                consider(&q);
            }
        }
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            if ctx.graph_in_dataset(gn) {
                for q in ctx.graph.quads_in_graph(gn, None, Some(&emb), None) {
                    consider(&q);
                }
            }
        }
        GraphName::Variable(_) | GraphName::Enumerate { .. } => {
            // 其一形态：GRAPH 变量图上下文下的 knn 未支撑（枚举全图语义待
            // 其二定义）——fail-closed 空结果
        }
    }
    hits.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    hits.into_iter()
        .take(k)
        .map(|(node, score)| {
            let mut b = HashMap::new();
            b.insert(node_var.to_string(), node);
            b.insert(
                RENA_KNN_SCORE_VAR.to_string(),
                Term::Literal(rena_rdf::term::Literal {
                    lexical: format!("{score:.6}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            );
            b
        })
        .collect()
}

/// 批 BS（ADR-BS7）：bestCandidate 参数字面量 "S_IRI|P_IRI" 解析——两段
/// trim 非空（IRI 词法宽松同 knn seeds 口径：垃圾输入 = 图内零匹配零行）；
/// 超两段/空段 → None（`|` 是 IRIREF 禁字符，分隔无歧义）
fn parse_best_candidate_arg(lex: &str) -> Option<(NamedNode, NamedNode)> {
    let mut it = lex.split('|');
    let s = it.next()?.trim();
    let p = it.next()?.trim();
    if it.next().is_some() || s.is_empty() || p.is_empty() {
        return None;
    }
    Some((NamedNode::new(s), NamedNode::new(p)))
}

/// 批 BS：单 reifier 的 oag:confidence 数值注解取值——多条注解取最大
/// （同 reifier 病态重复注解的确定性口径）；非数值词法跳过（无效注解，
/// knn 维度不齐跳过同口径）；图路由与主函数同口径
fn reifier_confidence<G: Graph>(
    graph: &GraphName,
    reifier: &Term,
    conf: &NamedNode,
    ctx: &ExecCtx<'_, G>,
) -> Option<f64> {
    let mut out: Option<f64> = None;
    let mut visit = |l: &rena_rdf::term::Literal| {
        if let Ok(v) = l.lexical.trim().parse::<f64>() {
            if out.is_none_or(|c| v > c) {
                out = Some(v);
            }
        }
    };
    match graph {
        GraphName::Default => {
            for q in ctx.default_view_quads(Some(reifier), Some(conf), None) {
                if let Term::Literal(l) = &q.o {
                    visit(l);
                }
            }
        }
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            if ctx.graph_in_dataset(gn) {
                for q in ctx
                    .graph
                    .quads_in_graph(gn, Some(reifier), Some(conf), None)
                {
                    if let Term::Literal(l) = &q.o {
                        visit(l);
                    }
                }
            }
        }
        GraphName::Variable(_) | GraphName::Enumerate { .. } => {}
    }
    out
}

/// 批 BS（ADR-BS7）：BestCandidateScan 执行——rdf:reifies 桶扫 triple term
/// 匹配 (s, p, *) 的 reifier，再取其 oag:confidence 数值注解，候选值按最高
/// confidence **单行**输出（?obj + ?rena_score = confidence，P2 #16 多候选
/// 不覆盖语义的查询面）；并列取对象 Term 序首（确定性）；同一 (s,p,o) 多
/// reifier = 多次断言，取最大 confidence（与枚举序无关）；无任何有效注解
/// 候选 = 零行（fail-closed 不静默回退无置信度值）。图路由与 knn 同口径
/// （Default = default_view_quads / Named = quads_in_graph；Variable/
/// Enumerate 未支撑 fail-closed 空结果——批 AD 其一口径）。
fn execute_best_candidate_scan<G: Graph>(
    node_var: &str,
    subject: &NamedNode,
    predicate: &NamedNode,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
) -> Vec<Bindings> {
    let reifies = NamedNode::new(RDF_REIFIES);
    let conf = NamedNode::new(OAG_CONFIDENCE);
    // 第一遍：reifier 声明桶扫——`_:r rdf:reifies <<(s p o)>>` 且 triple
    // term 主谓匹配 → (候选对象, reifier) 对
    let mut pairs: Vec<(Term, Term)> = Vec::new();
    let mut collect = |q: &rena_rdf::Quad| {
        if let Term::Triple(tt) = &q.o {
            let s_hit = matches!(&*tt.s, Term::NamedNode(n) if n == subject);
            if s_hit && tt.p == *predicate {
                pairs.push((tt.o.as_ref().clone(), q.s.clone()));
            }
        }
    };
    match graph {
        GraphName::Default => {
            for q in ctx.default_view_quads(None, Some(&reifies), None) {
                collect(&q);
            }
        }
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            if ctx.graph_in_dataset(gn) {
                for q in ctx.graph.quads_in_graph(gn, None, Some(&reifies), None) {
                    collect(&q);
                }
            }
        }
        GraphName::Variable(_) | GraphName::Enumerate { .. } => return vec![],
    }
    if pairs.is_empty() {
        return vec![];
    }
    // 第二遍：置信度聚合（对象 → 最大 confidence）
    let mut best: HashMap<Term, f64> = HashMap::new();
    for (o, reifier) in &pairs {
        if let Some(c) = reifier_confidence(graph, reifier, &conf, ctx) {
            let e = best.entry(o.clone()).or_insert(f64::NEG_INFINITY);
            if c > *e {
                *e = c;
            }
        }
    }
    // 最高分单行；并列取对象 Term 序首（max_by 比较器：conf 降序 + 对象
    // 升序的合成序取最大 = 并列时词法序小者胜）
    let winner = best.into_iter().max_by(|a, b| {
        a.1.partial_cmp(&b.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.0.cmp(&a.0))
    });
    match winner {
        None => vec![],
        Some((obj, c)) => {
            let mut b = HashMap::new();
            b.insert(node_var.to_string(), obj);
            b.insert(
                RENA_KNN_SCORE_VAR.to_string(),
                Term::Literal(rena_rdf::term::Literal {
                    lexical: format!("{c:.6}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            );
            vec![b]
        }
    }
}

/// 批 AH（ADR-AH1）：knn_ann 参数字面量 "v1,v2,...|k|ef" 解析——ef 段可缺省
/// （= RENA_KNN_ANN_DEFAULT_EF）；f64 词法宽松同 parse_knn_arg；k ≥ 1、
/// ef ≥ 1、维度 ≥ 1；超三段/词法坏 → None
/// 批 CE Wave 2b（P3 #14）：第四段（可选）= 字段 IRI（缺省 = rena:embedding）
fn parse_knn_ann_arg(lex: &str) -> Option<(Vec<f64>, usize, usize, String)> {
    let mut it = lex.split('|');
    let vec_s = it.next()?;
    let k_s = it.next()?;
    let ef_s = it.next();
    let field_s = it.next();
    if it.next().is_some() {
        return None; // 超四段拒绝
    }
    let field = field_s.map(str::trim).unwrap_or(RENA_EMBEDDING).to_string();
    if field.is_empty() {
        return None;
    }
    let k: usize = k_s.trim().parse().ok()?;
    if k == 0 {
        return None;
    }
    let ef = match ef_s {
        Some(s) => {
            let e: usize = s.trim().parse().ok()?;
            if e == 0 {
                return None;
            }
            e
        }
        None => RENA_KNN_ANN_DEFAULT_EF,
    };
    let mut v = Vec::new();
    for c in vec_s.split(',') {
        v.push(c.trim().parse::<f64>().ok()?);
    }
    if v.is_empty() {
        return None;
    }
    Some((v, k, ef, field))
}

/// 批 AH（ADR-AH1）：rena:embedding 向量词法 "f1,f2,..." 解析（simple
/// literal）——批 AK（ADR-AK2）起委托 rena-storage hnsw 模块单源
/// （parse_embedding_vector：trim + Rust f64 词法，逐字同口径——精确路径
/// 逐字不变军规下此处为委托不改写，两侧零漂移）
fn parse_embedding_literal(lex: &str) -> Option<Vec<f64>> {
    rena_storage::hnsw::parse_embedding_vector(lex)
}

/// 批 AK（ADR-AK3）：**图内容级** HNSW 建库单源——fuseki 注入缓存
/// （AppState.resolve_hnsw 重建路径）与算子内建路径（下方
/// build_hnsw_over_embeddings 常见两臂委托）同一迭代序：
/// Default = `graph.quads` / Named = `quads_in_graph`（谓语桶扫描序）——
/// 同参数同插入序 ⇒ 两路径索引逐字段相等（SPQ-200 对拍锚）。
/// 图变量/枚举上下文 = 空库（同批 AD/AH fail-closed 口径）
pub fn build_hnsw_over_graph_content<G: Graph>(
    graph: &G,
    target: &GraphName,
    dim: usize,
    field: &str,
) -> HnswIndex<Term> {
    // 批 CE Wave 2b（P3 #14）：字段参数化——每字段独立 HNSW（谓语桶扫描键）
    let mut idx = HnswIndex::new(HnswParams::default());
    let emb = NamedNode::new(field);
    let mut feed = |q: &rena_rdf::Quad| {
        if let Term::Literal(l) = &q.o {
            if let Some(v) = parse_embedding_literal(&l.lexical) {
                if v.len() == dim {
                    idx.insert(v, q.s.clone());
                }
            }
        }
    };
    match target {
        GraphName::Default => {
            for q in graph.quads(None, Some(&emb), None) {
                feed(&q);
            }
        }
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            for q in graph.quads_in_graph(gn, None, Some(&emb), None) {
                feed(&q);
            }
        }
        GraphName::Variable(_) | GraphName::Enumerate { .. } => {
            // 同批 AD/AH 其一形态：GRAPH 变量图上下文未支撑 → 空库 fail-closed
        }
    }
    idx
}

/// 批 AH（ADR-AH3）：knn_ann 惰性建库——图路由与批 AD execute_knn_scan 同
/// 口径（Default = default_view_quads / Named = quads_in_graph，GRAPH 变量
/// 上下文未支撑 → 空库 fail-closed）；向量维度不齐跳过（维度 = 查询维度，
/// 满足 HnswIndex 维度一致契约）；确定性：缺省种子 + 插入序 = 谓语桶扫描序。
/// 批 AK（ADR-AK3）：无显式数据集默认图/命名图两臂委托图内容级单源
/// （与注入缓存重建同迭代序）；显式数据集（FROM）/union 视图臂维持视图
/// 取数（注入缓存不适用面——查询特定数据面，算子内建兜底）
fn build_hnsw_over_embeddings<G: Graph>(
    dim: usize,
    graph: &GraphName,
    field: &str,
    ctx: &ExecCtx<'_, G>,
) -> HnswIndex<Term> {
    match graph {
        GraphName::Default if !ctx.has_dataset() && !ctx.union_default => {
            build_hnsw_over_graph_content(ctx.graph, &GraphName::Default, dim, field)
        }
        GraphName::Named(gn) | GraphName::DefaultSource(gn) if ctx.graph_in_dataset(gn) => {
            // FROM NAMED 排除面在进入前拦截（gn ∉ from_named → 空库，维持
            // 既有语义）；图内容取数与单源同迭代序
            build_hnsw_over_graph_content(ctx.graph, &GraphName::Named(gn.clone()), dim, field)
        }
        GraphName::Named(_) | GraphName::DefaultSource(_) => {
            // 显式数据集且 gn ∉ FROM NAMED：空库（既有语义逐字保留）
            HnswIndex::new(HnswParams::default())
        }
        _ => {
            let mut idx = HnswIndex::new(HnswParams::default());
            let emb = NamedNode::new(field);
            let mut feed = |q: &rena_rdf::Quad| {
                if let Term::Literal(l) = &q.o {
                    if let Some(v) = parse_embedding_literal(&l.lexical) {
                        if v.len() == dim {
                            idx.insert(v, q.s.clone());
                        }
                    }
                }
            };
            match graph {
                GraphName::Default => {
                    for q in ctx.default_view_quads(None, Some(&emb), None) {
                        feed(&q);
                    }
                }
                GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
                    if ctx.graph_in_dataset(gn) {
                        for q in ctx.graph.quads_in_graph(gn, None, Some(&emb), None) {
                            feed(&q);
                        }
                    }
                }
                GraphName::Variable(_) | GraphName::Enumerate { .. } => {
                    // 同批 AD 其一形态：GRAPH 变量图上下文未支撑 → 空库 fail-closed
                }
            }
            idx
        }
    }
}

/// 批 AK（ADR-AK3）：HNSW 命中 → 输出绑定单源——注入/内建两路径共用
///（?node + ?rena_score，xsd 词法六位小数——与批 AD 精确路径输出形态逐字一致）
fn hnsw_hits_to_bindings(node_var: &str, hits: Vec<(&Term, f64)>) -> Vec<Bindings> {
    hits.into_iter()
        .map(|(node, score)| {
            let mut b = HashMap::new();
            b.insert(node_var.to_string(), node.clone());
            b.insert(
                RENA_KNN_SCORE_VAR.to_string(),
                Term::Literal(rena_rdf::term::Literal {
                    lexical: format!("{score:.6}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            );
            b
        })
        .collect()
}

/// 批 AH（ADR-AH1/AH3）：KnnAnnScan 执行——首次执行惰性物化 HnswIndex
/// （查询级缓存：join 右支逐左行重入等多次执行共享 Rc 单实例，同批 Q2
/// union_view 先例）；近似 top-k 欧氏距离升序，输出 ?node + ?rena_score
/// （xsd:double 词法六位小数——与批 AD 精确路径输出形态逐字一致）。
/// 批 AK（ADR-AK3）：注入缓存优先——ExecConfig 注入解析器给出 (graph,
/// dim) → 共享索引即直用（Shared 零拷贝入槽，join 重入不再解析）；解析
/// None 或图上下文不适用（显式数据集/union 视图下的默认图）→ 回退算子
/// 内建路径（Owned，批 AH 行为不变路径逐字保留）
fn knn_ann_cache_key<G: Graph>(
    graph: &GraphName,
    field: &str,
    dim: usize,
    ctx: &ExecCtx<'_, G>,
) -> KnnAnnCacheKey {
    let (tag, gname) = match graph {
        GraphName::Default => (
            0,
            ctx.active_default_graph
                .as_ref()
                .map(|n| n.0.clone())
                .unwrap_or_default(),
        ),
        GraphName::Named(gn) => (1, gn.0.clone()),
        GraphName::DefaultSource(gn) => (2, gn.0.clone()),
        GraphName::Variable(v) => (3, v.0.clone()),
        GraphName::Enumerate { .. } => (4, String::new()),
    };
    (
        tag,
        gname,
        ctx.union_default,
        ctx.has_dataset(),
        field.to_string(),
        dim,
    )
}

fn execute_knn_ann_scan<G: Graph>(
    node_var: &str,
    query_vec: &[f64],
    k: usize,
    ef: usize,
    graph: &GraphName,
    field: &str,
    ctx: &ExecCtx<'_, G>,
) -> Vec<Bindings> {
    let key = knn_ann_cache_key(graph, field, query_vec.len(), ctx);
    let has_cached = ctx.knn_ann_cache.borrow().contains_key(&key);
    if !has_cached {
        // 注入适用面门控：默认图仅「无显式数据集且非 union 视图」可注入
        //（FROM/union 视图 = 查询特定数据面，共享索引内容不对应——正确性
        // 优先）；命名图须 FROM NAMED 可达（gn ∉ from_named = 内建路径空库
        // 语义，注入解析器不知查询数据集子句——不可放行）
        let injectable = match graph {
            GraphName::Default => !ctx.has_dataset() && !ctx.union_default,
            GraphName::Named(gn) | GraphName::DefaultSource(gn) => ctx.graph_in_dataset(gn),
            GraphName::Variable(_) | GraphName::Enumerate { .. } => false,
        };
        let shared = if injectable {
            // 批 CE Wave 2b（P3 #14）：provider 键 = (图, 字段, 维度)——
            // 每字段独立索引（复合向量键的 FieldId 维）
            ctx.embedding_index
                .and_then(|resolve| resolve(graph, field, query_vec.len()))
        } else {
            None
        };
        let slot_val = match shared {
            Some(idx) => IndexRef::Shared(idx),
            None => IndexRef::Owned(Box::new(build_hnsw_over_embeddings(
                query_vec.len(),
                graph,
                field,
                ctx,
            ))),
        };
        ctx.knn_ann_cache.borrow_mut().insert(key.clone(), slot_val);
    }
    let map = ctx.knn_ann_cache.borrow();
    let Some(idx) = map.get(&key) else {
        return Vec::new();
    };
    hnsw_hits_to_bindings(node_var, idx.index().search_with_ef(query_vec, k, ef))
}

/// 批 AO（ADR-AO2）：PprScan 执行——查询期物化邻接 + 幂迭代（ppr.rs 算法
/// 单源）；图路由与批 AD execute_knn_scan 同口径（Default = default_view_quads
/// 视图 / Named = FROM NAMED 可达判定 + quads_in_graph / GRAPH 变量上下文
/// 未支撑 → 空解 fail-closed）。输出 ?node + ?rena_score（归一分降序，
/// xsd 词法六位小数——批 AD/AH 输出形态同款）。
pub(crate) fn execute_ppr_scan<G: Graph>(
    node_var: &str,
    seeds: &[String],
    damping: f64,
    preds: Option<&[String]>,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
) -> Vec<Bindings> {
    let hits = match graph {
        GraphName::Default => ppr::ppr_core(
            ctx.default_view_quads(None, None, None),
            seeds,
            damping,
            preds,
        ),
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            if ctx.graph_in_dataset(gn) {
                ppr::ppr_over_graph_content(ctx.graph, graph, seeds, damping, preds)
            } else {
                Vec::new()
            }
        }
        // 同批 AD/AH 其一形态：GRAPH 变量图上下文未支撑 → 空解 fail-closed
        GraphName::Variable(_) | GraphName::Enumerate { .. } => Vec::new(),
    };
    hits.into_iter()
        .map(|(node, score)| {
            let mut b = HashMap::new();
            b.insert(node_var.to_string(), node);
            b.insert(
                ppr::RENA_PPR_SCORE_VAR.to_string(),
                Term::Literal(rena_rdf::term::Literal {
                    lexical: format!("{score:.6}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            );
            b
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn execute_ppr_pipe_tracked<G: Graph>(
    input: &PhysicalOp,
    node_var: &str,
    seed_var: &str,
    damping: f64,
    preds: Option<&[String]>,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    let seed_tracked = execute_inner_tracked(input, ctx, depth + 1, None)?;
    if seed_tracked.rows.is_empty() {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let mut seen = HashSet::new();
    let mut seeds = Vec::new();
    for row in &seed_tracked.rows {
        if let Some(Term::NamedNode(nn)) = row.get(seed_var) {
            if seen.insert(nn.0.clone()) {
                seeds.push(nn.0.clone());
            }
        }
    }
    drop(seed_tracked);
    if seeds.is_empty() {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    tracked_from_rows(execute_ppr_scan(
        node_var, &seeds, damping, preds, graph, ctx,
    ))
}

/// 批 AQ（ADR-AQ3）：ScoreScan 执行——图内全部主语节点（首见序去重）经
/// 注入 scorer 批量打分（rena:score 叶算子 = 模式 A 最小手工计划，深查
/// §10.4；完整「BGP 候选流打分」归 v3 优化器接线，ADR-AQ3 形态裁决）。
///
/// - **候选收集**：图路由与批 AD/AH/AO 同口径（Default = default_view_quads
///   视图 / Named = FROM NAMED 可达判定 + quads_in_graph / GRAPH 变量·枚举
///   上下文未支撑 → 零候选 fail-closed）；主语首见序去重（MemoryDataset
///   BTreeMap 序 = 确定性）；
/// - **空图短路**（深查 §6.1「空图/无候选」行）：零候选 → 空结果**不调
///   scorer**（省调用）；
/// - **fail-closed 解析**（深查 §6.1「无可用 scorer」行）：无注入/未注册
///   → UnknownFunction 通道报错（HTTP 400 语义）——**不静默退化**；
/// - **分批 + 软限**（ADR-AQ4）：按 max_batch 分批摊销调用；批间 + 批后
///   elapsed 检查（WallInstant 同款 wasm 假钟退化口径——std 同步调用
///   无从强杀在途，超限按失败策略处理）；
/// - **条数契约**（深查 §2.1 ensureEq 同款）：返回分数条数 ≠ 批候选条数
///   → 按失败策略处理；
/// - **钳制**（深查 §6.1「NaN/越界」行）：NaN → 0、越界 → [0,1] 端点值；
/// - **输出降序**（ADR-AQ3 裁决：score 高=好——与 knn 距离升序〔近=好〕
///   口径相反；稳定排序同分保持首见序），?rena_score 词法六位小数
///   （批 AD/AH/AO 输出形态同款）；
/// - **降级**（DegradeToSymbolic，ADR-AQ4）：候选原序返回 +
///   `?rena_score` 不绑定（观测标注 = 装配侧 stats.degraded）。
fn execute_score_scan<G: Graph>(
    node_var: &str,
    model: &str,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    // 候选收集：图内全部主语节点（首见序去重）
    let mut seen: HashSet<Term> = HashSet::new();
    let mut candidates: Vec<Term> = Vec::new();
    {
        let mut collect = |q: &rena_rdf::Quad| {
            if seen.insert(q.s.clone()) {
                candidates.push(q.s.clone());
            }
        };
        match graph {
            GraphName::Default => {
                for q in ctx.default_view_quads(None, None, None) {
                    collect(&q);
                }
            }
            GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
                if ctx.graph_in_dataset(gn) {
                    for q in ctx.graph.quads_in_graph(gn, None, None, None) {
                        collect(&q);
                    }
                }
            }
            // 同批 AD/AH/AO：GRAPH 变量图上下文未支撑 → 零候选 fail-closed
            GraphName::Variable(_) | GraphName::Enumerate { .. } => {}
        }
    }
    // 空图短路（深查 §6.1：无候选不调 scorer——省调用）
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // fail-closed 解析（深查 §6.1：无可用 scorer → 报错不静默退化）
    let Some(resolver) = ctx.score_registry else {
        return Err(ExprError::UnknownFunction(format!(
            "rena:score scorer not resolved: no score registry injected (model {model:?})"
        )));
    };
    let Some(handle) = resolver(model) else {
        return Err(ExprError::UnknownFunction(format!(
            "rena:score scorer not found: {model:?}（未注册或未注入）"
        )));
    };
    // 候选预算硬闸（深查 §10.2.1：v2 取 truncate 策略；EXPLAIN/结果元数据
    // 标注归 v3——rena-sparql 无 tracing 面，截断行为台账披露）
    let cap = if handle.max_candidates == 0 {
        usize::MAX
    } else {
        handle.max_candidates
    };
    if candidates.len() > cap {
        candidates.truncate(cap);
    }
    // 分批 + 软限（ADR-AQ4）：批间预检查放弃后续批；批后总检查弃用结果
    let deadline = WallInstant::now() + std::time::Duration::from_millis(handle.timeout_ms);
    let timed_out = || handle.timeout_ms > 0 && WallInstant::now() > deadline;
    let batch_size = handle.max_batch.max(1);
    let mut scores: Vec<f64> = Vec::with_capacity(candidates.len());
    for chunk in candidates.chunks(batch_size) {
        if timed_out() {
            return score_failure(
                &handle.on_failure,
                &candidates,
                node_var,
                "timeout".to_string(),
            );
        }
        // 批 BB（ADR-BB3）：批计时记录（stats None 零开销；wasm 假钟退化恒 0）
        let t0 = WallInstant::now();
        let call_result = (handle.call)(chunk);
        if let Some(stats) = ctx.score_stats {
            stats.record(model, chunk.len(), t0.elapsed().as_secs_f64() * 1000.0);
        }
        match call_result {
            Ok(batch_scores) => {
                // 条数契约（深查 §2.1——包装层校验，违反按失败策略处理）
                if batch_scores.len() != chunk.len() {
                    return score_failure(
                        &handle.on_failure,
                        &candidates,
                        node_var,
                        format!(
                            "count contract violated: expected {}, got {}",
                            chunk.len(),
                            batch_scores.len()
                        ),
                    );
                }
                scores.extend(batch_scores);
            }
            Err(msg) => {
                return score_failure(&handle.on_failure, &candidates, node_var, msg);
            }
        }
    }
    if timed_out() {
        return score_failure(
            &handle.on_failure,
            &candidates,
            node_var,
            "timeout".to_string(),
        );
    }
    // 钳制（深查 §6.1）+ 降序稳定排序（同分保持首见序）
    let mut scored: Vec<(Term, f64)> = candidates
        .into_iter()
        .zip(scores)
        .map(|(node, s)| (node, clamp_score(s)))
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(scored
        .into_iter()
        .map(|(node, score)| {
            let mut b = HashMap::new();
            b.insert(node_var.to_string(), node);
            b.insert(
                RENA_KNN_SCORE_VAR.to_string(),
                Term::Literal(rena_rdf::term::Literal {
                    lexical: format!("{score:.6}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            );
            b
        })
        .collect())
}

/// 批 AZ（ADR-AZ2）：ScorePipe 执行——模式 A 候选流。Join(L, ScoreScan)
/// 语义逐点复刻（ADR-AZ1 等价论证表）：
///
/// - **input 物化**（row_cap None——Join 帧阻断口径）：rows 空 → 空结果
///   短路（省候选集全图扫描）；候选集收集同 ScoreScan 图口径（Default =
///   default_view_quads 视图 / Named = FROM NAMED 可达判定 / GRAPH 变量·
///   枚举上下文 → 零候选 fail-closed）；候选空 → 空结果**不调 scorer**
///   （且先于 resolver 解析——SPQ-207 锁口径保持）；
/// - **打分对象** = 绑定行 node 值（∈ 候选集者，去重保序）∪（存在未绑定
///   行 → 全候选）——c′ ≤ N 恒成立（行 node 必在候选集才保留）；
/// - **硬闸/分批/软限/条数契约/钳制/失败策略**与 ScoreScan 逐字同口径
///   （max_candidates 截断后的 node 视同无分 → 行丢弃 = ScoreScan 截断后
///   join 语义一致）；
/// - **组装**：绑定路径行序 = input 序（IndexNestedLoop 左行序优先），行
///   附加 `?rena_score`（已绑定 ?rena_score 时词法 Term 等值检查——与
///   compatible 的 Term 相等同口径）；未绑定行 = 笛卡尔路径（行 × 候选
///   按分降序 = ScoreScan 行序）；降级（DegradeToSymbolic）= 有效候选集
///   内原序 + 不绑分（= 降级 ScoreScan join 语义）。
fn execute_score_pipe_tracked<G: Graph>(
    input: &PhysicalOp,
    node_var: &str,
    model: &str,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    let tracked = execute_inner_tracked(input, ctx, depth + 1, None)?;
    if tracked.rows.is_empty() {
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let TrackedRows { rows, mut mem } = tracked;
    let out = execute_score_pipe_rows(rows, node_var, model, graph, ctx)?;
    if mem.has_lease() {
        mem.adjust_to(estimate_rows_bytes(&out))?;
    }
    Ok(TrackedRows::new(out, mem))
}

pub(crate) fn execute_score_pipe_rows<G: Graph>(
    rows: Vec<Bindings>,
    node_var: &str,
    model: &str,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
) -> Result<Vec<Bindings>, ExprError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    // 候选集收集（ScoreScan 同口径——图内全部主语节点首见序去重）
    let mut seen: HashSet<Term> = HashSet::new();
    let mut candidates: Vec<Term> = Vec::new();
    {
        let mut collect = |q: &rena_rdf::Quad| {
            if seen.insert(q.s.clone()) {
                candidates.push(q.s.clone());
            }
        };
        match graph {
            GraphName::Default => {
                for q in ctx.default_view_quads(None, None, None) {
                    collect(&q);
                }
            }
            GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
                if ctx.graph_in_dataset(gn) {
                    for q in ctx.graph.quads_in_graph(gn, None, None, None) {
                        collect(&q);
                    }
                }
            }
            GraphName::Variable(_) | GraphName::Enumerate { .. } => {}
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let cand_set: HashSet<&Term> = candidates.iter().collect();
    let has_unbound = rows.iter().any(|r| !r.contains_key(node_var));
    // 打分对象：绑定行 node ∩ 候选集（去重保序）∪ 未绑定行的全候选
    let mut to_score: Vec<Term> = Vec::new();
    let mut score_seen: HashSet<Term> = HashSet::new();
    for row in &rows {
        if let Some(t) = row.get(node_var) {
            if cand_set.contains(t) && score_seen.insert(t.clone()) {
                to_score.push(t.clone());
            }
        }
    }
    if has_unbound {
        for c in &candidates {
            if score_seen.insert(c.clone()) {
                to_score.push(c.clone());
            }
        }
    }
    // fail-closed 解析（同 ScoreScan：无注入/未注册 → 报错不静默退化）
    let Some(resolver) = ctx.score_registry else {
        return Err(ExprError::UnknownFunction(format!(
            "rena:score scorer not resolved: no score registry injected (model {model:?})"
        )));
    };
    let Some(handle) = resolver(model) else {
        return Err(ExprError::UnknownFunction(format!(
            "rena:score scorer not found: {model:?}（未注册或未注入）"
        )));
    };
    // 候选预算硬闸（截断后的 node 视同无分 → 行丢弃 = ScoreScan 截断后 join）
    let cap = if handle.max_candidates == 0 {
        usize::MAX
    } else {
        handle.max_candidates
    };
    if to_score.len() > cap {
        to_score.truncate(cap);
    }
    // 分批 + 软限（ScoreScan 同款批间预检/批后总检）
    let deadline = WallInstant::now() + std::time::Duration::from_millis(handle.timeout_ms);
    let timed_out = || handle.timeout_ms > 0 && WallInstant::now() > deadline;
    let batch_size = handle.max_batch.max(1);
    let mut scores: Vec<f64> = Vec::with_capacity(to_score.len());
    for chunk in to_score.chunks(batch_size) {
        if timed_out() {
            return score_pipe_failure(
                &handle.on_failure,
                node_var,
                &to_score,
                &rows,
                "timeout".to_string(),
            );
        }
        // 批 BB（ADR-BB3）：批计时记录（同 ScoreScan 口径）
        let t0 = WallInstant::now();
        let call_result = (handle.call)(chunk);
        if let Some(stats) = ctx.score_stats {
            stats.record(model, chunk.len(), t0.elapsed().as_secs_f64() * 1000.0);
        }
        match call_result {
            Ok(batch_scores) => {
                if batch_scores.len() != chunk.len() {
                    return score_pipe_failure(
                        &handle.on_failure,
                        node_var,
                        &to_score,
                        &rows,
                        format!(
                            "count contract violated: expected {}, got {}",
                            chunk.len(),
                            batch_scores.len()
                        ),
                    );
                }
                scores.extend(batch_scores);
            }
            Err(msg) => {
                return score_pipe_failure(&handle.on_failure, node_var, &to_score, &rows, msg);
            }
        }
    }
    if timed_out() {
        return score_pipe_failure(
            &handle.on_failure,
            node_var,
            &to_score,
            &rows,
            "timeout".to_string(),
        );
    }
    // 钳制 + 分表（同 node 跨行共享——去重打分摊销）
    let score_map: HashMap<Term, f64> = to_score
        .into_iter()
        .zip(scores)
        .map(|(t, s)| (t, clamp_score(s)))
        .collect();
    // 未绑定行的展开序：候选按分降序（ScoreScan 行序口径——同分保持首见序）
    let mut ranked: Vec<(Term, f64)> = candidates
        .iter()
        .filter_map(|c| score_map.get(c).map(|s| (c.clone(), *s)))
        .collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let score_lit = |s: f64| {
        Term::Literal(rena_rdf::term::Literal {
            lexical: format!("{s:.6}"),
            datatype: None,
            lang: None,
            dir: None,
        })
    };
    let mut out: Vec<Bindings> = Vec::new();
    for mut row in rows {
        match row.get(node_var) {
            // 绑定路径：node ∈ 有效打分集才有分（否则 join 零匹配 → 丢弃行）
            Some(t) => {
                let Some(&s) = score_map.get(t) else {
                    continue;
                };
                let lit = score_lit(s);
                // ?rena_score 已绑定（罕见形态）：词法 Term 等值 = compatible
                // join 同口径——等保留（同值覆写无差）、不等丢弃
                if let Some(existing) = row.get(RENA_KNN_SCORE_VAR) {
                    if *existing != lit {
                        continue;
                    }
                }
                row.insert(RENA_KNN_SCORE_VAR.to_string(), lit);
                out.push(row);
            }
            // 未绑定路径：行 × 全候选按分降序展开（IndexNestedLoop 左行序/
            // 右行序内层级联一致）
            None => {
                for (cand, s) in &ranked {
                    let mut r = row.clone();
                    r.insert(node_var.to_string(), cand.clone());
                    r.insert(RENA_KNN_SCORE_VAR.to_string(), score_lit(*s));
                    out.push(r);
                }
            }
        }
    }
    Ok(out)
}

/// 批 AZ（ADR-AZ2）：ScorePipe 失败策略——Error → 显式查询错误（Eval 通道，
/// ScoreScan 同款）；DegradeToSymbolic → 有效候选集内原序返回 + 不绑分
/// （= 降级 ScoreScan join 语义：降级 ScoreScan 输出截断候选原序无分 →
/// join 后绑定行 node ∈ 有效集保留、未绑定行 × 有效集原序展开）
fn score_pipe_failure(
    policy: &ScoreFailurePolicy,
    node_var: &str,
    to_score: &[Term],
    rows: &[Bindings],
    reason: String,
) -> Result<Vec<Bindings>, ExprError> {
    match policy {
        ScoreFailurePolicy::Error => Err(ExprError::Value(format!(
            "rena:score scorer failure: {reason}"
        ))),
        ScoreFailurePolicy::DegradeToSymbolic => {
            let effective: HashSet<&Term> = to_score.iter().collect();
            let mut out: Vec<Bindings> = Vec::new();
            for row in rows {
                match row.get(node_var) {
                    Some(t) => {
                        if effective.contains(t) {
                            out.push(row.clone());
                        }
                    }
                    None => {
                        for t in to_score {
                            let mut r = row.clone();
                            r.insert(node_var.to_string(), t.clone());
                            out.push(r);
                        }
                    }
                }
            }
            Ok(out)
        }
    }
}

/// 批 AQ（ADR-AQ4）：打分失败策略应用——Error → 显式查询错误（Eval 通道）；
/// DegradeToSymbolic → 候选**原序**返回 + `?rena_score` 不绑定（绝不静默
/// 换语义，深查 §6.2）
fn score_failure(
    policy: &ScoreFailurePolicy,
    candidates: &[Term],
    node_var: &str,
    reason: String,
) -> Result<Vec<Bindings>, ExprError> {
    match policy {
        ScoreFailurePolicy::Error => Err(ExprError::Value(format!(
            "rena:score scorer failure: {reason}"
        ))),
        ScoreFailurePolicy::DegradeToSymbolic => Ok(candidates
            .iter()
            .map(|node| {
                let mut b = HashMap::new();
                b.insert(node_var.to_string(), node.clone());
                b
            })
            .collect()),
    }
}

/// 批 AQ（ADR-AQ4）：单分数钳制（深查 §6.1「scorer 返回 NaN/越界」行）：
/// NaN → 0.0、越界 → [0,1] 端点值（rena-neurosym circuit::clamp_score
/// 同语义——两 crate 无依赖边，装配层口径一致，ADR-AQ4 台账在册）
fn clamp_score(score: f64) -> f64 {
    if score.is_nan() || score < 0.0 {
        0.0
    } else if score > 1.0 {
        1.0
    } else {
        score
    }
}

/// 批 CE-A1（P2 #17 移门回拉）：真 LFTJ 执行器——逐变量 leapfrog 交。
///
/// 算法：环上原子各自经 `execute_scan` 物化匹配行（v1 前缀过滤形态——
/// 标准 LFTJ 的 trie 以「前缀 → 排序去重值集」映射替代）；按 `var_order`
/// 逐变量：各含该变量的原子产出**排序去重**候选值向量，leapfrog 交
///（二分 seek 推进游标，跳过不等值），交得值并入部分赋值递归下一变量。
/// 全深时输出累积赋值（行级去重）。结果多重集与二元 join 链逐字一致
///（SPQ-285~290 对拍锁）；稠密环性能锚 SPQ-290。
fn execute_leapfrog<G: Graph>(
    atoms: &[TriplePattern],
    var_order: &[Variable],
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
    row_cap: Option<usize>,
) -> Result<Vec<Bindings>, ExprError> {
    use rena_rdf::term::Term;
    use std::collections::BTreeSet;

    // 每原子物化匹配行 + 预投影：保存 (原值向量, 规范化比较键向量)，按字典序预排以支持 O(log n) trie 前缀二分查找
    let mut atom_rows: Vec<Vec<(Vec<Term>, Vec<Term>)>> = Vec::with_capacity(atoms.len());
    // 每原子的 环变量 → 投影列下标 映射（严格递增）
    let mut atom_cols: Vec<Vec<usize>> = Vec::with_capacity(atoms.len());
    for atom in atoms {
        ctx.tick_checkpoint()?;
        let rows = execute_scan(atom, graph, ctx, None, None)?;
        let cols: Vec<usize> = var_order
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                matches!(&atom.s, crate::ast::TermPat::Var(x) if *x == v.0)
                    || matches!(&atom.o, crate::ast::TermPat::Var(x) if *x == v.0)
            })
            .map(|(i, _)| i)
            .collect();
        let mut projected: Vec<(Vec<Term>, Vec<Term>)> = Vec::with_capacity(rows.len());
        for (ri, r) in rows.iter().enumerate() {
            if ri & 1023 == 0 {
                ctx.tick_checkpoint()?;
            }
            let mut orig = Vec::with_capacity(cols.len());
            let mut canon = Vec::with_capacity(cols.len());
            for &i in &cols {
                let t = &r[&var_order[i].0];
                canon.push(canonical_term_for_key(t));
                orig.push(t.clone());
            }
            projected.push((orig, canon));
        }
        projected.sort_by(|a, b| a.1.cmp(&b.1));
        projected.dedup_by(|a, b| a.1 == b.1);
        atom_rows.push(projected);
        atom_cols.push(cols);
    }

    let mut out: Vec<Bindings> = Vec::new();
    let mut seen: BTreeSet<Vec<Term>> = BTreeSet::new();
    // 部分赋值：assn[i] = var_order[i] 的已选定原值，canon_assn[i] = 对应规范比较键
    let mut assn: Vec<Option<Term>> = vec![None; var_order.len()];
    let mut canon_assn: Vec<Option<Term>> = vec![None; var_order.len()];

    struct Level {
        /// 本层（变量）交得的候选 (原值, 规范键)（按规范键升序去重）
        values: std::vec::IntoIter<(Term, Term)>,
    }
    let mut stack: Vec<Level> = Vec::new();

    // 基于有序前缀切片二分查找，零全表扫描提取当前深度唯一有序候选并执行 leapfrog seek 交集
    fn intersect_at<G: Graph>(
        depth: usize,
        atoms: &[TriplePattern],
        atom_rows: &[Vec<(Vec<Term>, Vec<Term>)>],
        atom_cols: &[Vec<usize>],
        canon_assn: &[Option<Term>],
        ctx: &ExecCtx<'_, G>,
    ) -> Result<Vec<(Term, Term)>, ExprError> {
        use rena_rdf::term::Term;
        let mut acc: Option<Vec<(Term, Term)>> = None;
        for (ai, _atom) in atoms.iter().enumerate() {
            ctx.tick_checkpoint()?;
            let Some(pos) = atom_cols[ai].iter().position(|&c| c == depth) else {
                continue; // 原子不含本变量
            };
            let rows = &atom_rows[ai];
            let cols = &atom_cols[ai];
            let cmp_prefix = |row_keys: &[Term]| -> std::cmp::Ordering {
                for ri in 0..pos {
                    let target = canon_assn[cols[ri]].as_ref().expect("已赋值");
                    let ord = row_keys[ri].cmp(target);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                std::cmp::Ordering::Equal
            };
            let lo = rows.partition_point(|r| cmp_prefix(&r.1) == std::cmp::Ordering::Less);
            let hi =
                lo + rows[lo..].partition_point(|r| cmp_prefix(&r.1) == std::cmp::Ordering::Equal);
            if lo == hi {
                return Ok(Vec::new());
            }
            // 因 rows 整体按 canon_keys 字典序排序，且 lo..hi 前 pos 列全部相等，故 pos 列天然升序
            let mut vals: Vec<(Term, Term)> = Vec::new();
            for (idx, (orig_row, key_row)) in rows[lo..hi].iter().enumerate() {
                if idx & 1023 == 0 {
                    ctx.tick_checkpoint()?;
                }
                let k = &key_row[pos];
                if vals.last().is_none_or(|(_, last_k)| last_k != k) {
                    vals.push((orig_row[pos].clone(), k.clone()));
                }
            }
            acc = Some(match acc {
                None => vals,
                Some(prev) => leapfrog_intersect(&prev, &vals),
            });
            if acc.as_ref().is_some_and(|a| a.is_empty()) {
                return Ok(Vec::new());
            }
        }
        Ok(acc.unwrap_or_default())
    }

    /// leapfrog 交：两预规范化排序向量的零分配 seek 交集（二分推进，跳过不等前缀）
    fn leapfrog_intersect(a: &[(Term, Term)], b: &[(Term, Term)]) -> Vec<(Term, Term)> {
        let (mut i, mut j) = (0usize, 0usize);
        let mut out = Vec::new();
        while i < a.len() && j < b.len() {
            match a[i].1.cmp(&b[j].1) {
                std::cmp::Ordering::Equal => {
                    out.push(a[i].clone());
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => {
                    let kb = &b[j].1;
                    i += a[i..].partition_point(|x| &x.1 < kb);
                }
                std::cmp::Ordering::Greater => {
                    let ka = &a[i].1;
                    j += b[j..].partition_point(|x| &x.1 < ka);
                }
            }
        }
        out
    }

    let first = intersect_at(0, atoms, &atom_rows, &atom_cols, &canon_assn, ctx)?;
    stack.push(Level {
        values: first.into_iter(),
    });
    while !stack.is_empty() {
        ctx.tick_checkpoint()?;
        let depth = stack.len() - 1;
        let next_val = stack.last_mut().expect("非空").values.next();
        match next_val {
            Some((orig_v, canon_v)) => {
                assn[depth] = Some(orig_v);
                canon_assn[depth] = Some(canon_v);
                if depth + 1 == var_order.len() {
                    // 全深：输出（行级去重——多 quad 同绑定的重复行归一）
                    let key: Vec<Term> = canon_assn
                        .iter()
                        .map(|t| t.clone().expect("全深已赋值"))
                        .collect();
                    if seen.insert(key) {
                        let mut row = Bindings::new();
                        for (i, t) in assn.iter().enumerate() {
                            row.insert(var_order[i].0.clone(), t.clone().expect("全深"));
                        }
                        ctx.row_checkpoint()?;
                        out.push(row);
                        if let Some(cap) = row_cap {
                            if out.len() >= cap {
                                return Ok(out);
                            }
                        }
                    }
                    assn[depth] = None;
                    canon_assn[depth] = None;
                } else {
                    let next =
                        intersect_at(depth + 1, atoms, &atom_rows, &atom_cols, &canon_assn, ctx)?;
                    if next.is_empty() {
                        assn[depth] = None; // 本值无延展——继续本层下一候选
                        canon_assn[depth] = None;
                    } else {
                        stack.push(Level {
                            values: next.into_iter(),
                        });
                    }
                }
            }
            None => {
                stack.pop();
                if !stack.is_empty() {
                    let parent = stack.len() - 1;
                    assn[parent] = None;
                    canon_assn[parent] = None;
                }
            }
        }
    }
    Ok(out)
}

pub(crate) enum ConcreteGraph<'a> {
    Single(Option<&'a NamedNode>),
    Empty,
    Complex,
}

pub(crate) enum DirectRhs<'a> {
    Var(&'a str),
    Const(Term),
}

pub(crate) enum PreparedRightProbe<'a> {
    Empty,
    Ready {
        g_id: u64,
        p_ord: u32,
        sv: &'a str,
        rhs: DirectRhs<'a>,
    },
    ReadyOpenPred {
        g_id: u64,
        sv: &'a str,
        pv: &'a str,
        ov: &'a str,
    },
    Fallback,
}

impl PreparedRightProbe<'_> {
    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. } | Self::ReadyOpenPred { .. })
    }
}

pub(crate) fn prepare_direct_scan_probe<'a, G: Graph>(
    pattern: &'a TriplePattern,
    graph: &'a GraphName,
    ctx: &ExecCtx<'_, G>,
) -> PreparedRightProbe<'a> {
    let TermPat::Var(sv) = &pattern.s else {
        return PreparedRightProbe::Fallback;
    };
    let g_opt = match ctx.concrete_target_graph(graph) {
        ConcreteGraph::Single(g) => g,
        ConcreteGraph::Empty => return PreparedRightProbe::Empty,
        ConcreteGraph::Complex => return PreparedRightProbe::Fallback,
    };
    match &pattern.p {
        PredicatePat::Iri(p_iri) => {
            let rhs = match &pattern.o {
                TermPat::Var(ov) if ov.as_str() != sv.as_str() => DirectRhs::Var(ov.as_str()),
                TermPat::Iri(oi) => DirectRhs::Const(Term::NamedNode(NamedNode::new(oi.clone()))),
                TermPat::Literal(lex, dt, None, dir) => DirectRhs::Const(Term::Literal(Literal {
                    lexical: lex.clone(),
                    datatype: dt.clone(),
                    lang: None,
                    dir: *dir,
                })),
                _ => return PreparedRightProbe::Fallback,
            };
            let p_nn = NamedNode::new(p_iri.clone());
            match ctx.graph.resolve_graph_pred_ids(g_opt, &p_nn) {
                ResolvedGraphPred::Unsupported => PreparedRightProbe::Fallback,
                ResolvedGraphPred::NotFound => PreparedRightProbe::Empty,
                ResolvedGraphPred::Found(g_id, p_ord) => PreparedRightProbe::Ready {
                    g_id,
                    p_ord,
                    sv: sv.as_str(),
                    rhs,
                },
            }
        }
        PredicatePat::Path(PathExpr::Iri(p_tok)) => {
            let Some(pv) = p_tok.strip_prefix('?') else {
                return PreparedRightProbe::Fallback;
            };
            let TermPat::Var(ov) = &pattern.o else {
                return PreparedRightProbe::Fallback;
            };
            if sv.as_str() == pv || sv.as_str() == ov.as_str() || pv == ov.as_str() {
                return PreparedRightProbe::Fallback;
            }
            match ctx.graph.resolve_graph_id(g_opt) {
                ResolvedGraphId::Unsupported => PreparedRightProbe::Fallback,
                ResolvedGraphId::NotFound => PreparedRightProbe::Empty,
                ResolvedGraphId::Found(g_id) => PreparedRightProbe::ReadyOpenPred {
                    g_id,
                    sv: sv.as_str(),
                    pv,
                    ov: ov.as_str(),
                },
            }
        }
        _ => PreparedRightProbe::Fallback,
    }
}

/// 内部通用直接点查：`s` 在 `lrow` 已绑定、反向已绑定 `o`（`Ready`）或绑定 `s` 的开放谓语（`ReadyOpenPred`），
/// 在非语言标签字面量时直查存储 ID。返回 `Ok(true)` 表示已直接消费 `lrow` 完成本行发射；返回 `Ok(false)` 走 `execute_scan` 兜底。
pub(crate) fn try_probe_direct_row<G: Graph>(
    lrow: &mut Option<join::LeftRow<'_>>,
    probe: &PreparedRightProbe<'_>,
    keep_unmatched: bool,
    ctx: &ExecCtx<'_, G>,
    mut emit: impl FnMut(Bindings),
) -> Result<bool, ExprError> {
    if let PreparedRightProbe::ReadyOpenPred { g_id, sv, pv, ov } = probe {
        enum OpenPredMatch {
            Fallback,
            Empty,
            Single(NamedNode, Term),
            Multi((NamedNode, Term), Vec<(NamedNode, Term)>),
        }
        let outcome = {
            let r = lrow.as_ref().expect("left row present").as_ref();
            let Some(s_term) = r.get(*sv) else {
                return Ok(false);
            };
            if term_has_lang(s_term) || r.contains_key(*pv) || r.contains_key(*ov) {
                return Ok(false);
            }
            let mut first: Option<(NamedNode, Term)> = None;
            let mut extra: Vec<(NamedNode, Term)> = Vec::new();
            if !ctx
                .graph
                .for_each_pred_object_by_id(*g_id, s_term, &mut |p_nn, o_term| {
                    if first.is_none() {
                        first = Some((p_nn, o_term));
                    } else {
                        extra.push((p_nn, o_term));
                    }
                })
            {
                OpenPredMatch::Fallback
            } else {
                match first {
                    None => OpenPredMatch::Empty,
                    Some(pair) if extra.is_empty() => OpenPredMatch::Single(pair.0, pair.1),
                    Some(pair) => OpenPredMatch::Multi(pair, extra),
                }
            }
        };
        ctx.check_graph_error()?;
        return match outcome {
            OpenPredMatch::Fallback => Ok(false),
            OpenPredMatch::Empty => {
                if keep_unmatched {
                    ctx.row_checkpoint()?;
                    emit(lrow.take().expect("left row present").into_bindings());
                } else {
                    let _ = lrow.take();
                }
                Ok(true)
            }
            OpenPredMatch::Single(p_nn, o_term) => {
                ctx.row_checkpoint()?;
                let mut row = lrow.take().expect("left row present").into_bindings();
                row.insert((*pv).to_string(), Term::NamedNode(p_nn));
                row.insert((*ov).to_string(), o_term);
                emit(row);
                Ok(true)
            }
            OpenPredMatch::Multi((p0, o0), extra) => {
                ctx.row_checkpoint()?;
                let mut row0 = lrow.as_ref().expect("left row present").clone_bindings();
                row0.insert((*pv).to_string(), Term::NamedNode(p0));
                row0.insert((*ov).to_string(), o0);
                emit(row0);
                let last_idx = extra.len() - 1;
                for (idx, (p_nn, o_term)) in extra.into_iter().enumerate() {
                    ctx.row_checkpoint()?;
                    let mut row = if idx == last_idx {
                        lrow.take().expect("left row present").into_bindings()
                    } else {
                        lrow.as_ref().expect("left row present").clone_bindings()
                    };
                    row.insert((*pv).to_string(), Term::NamedNode(p_nn));
                    row.insert((*ov).to_string(), o_term);
                    emit(row);
                }
                Ok(true)
            }
        };
    }

    let PreparedRightProbe::Ready {
        g_id,
        p_ord,
        sv,
        rhs,
    } = probe
    else {
        return Ok(false);
    };
    enum VarMatch {
        Fallback,
        CursorStreamOwned(String, rena_storage::TermCursor, Option<Term>),
        Single(Term),
        Multi(Term, Vec<Term>),
        Empty,
        AlreadyMatched(bool),
    }
    let var_match_or_const: Result<_, _> = (|| -> Result<_, ExprError> {
        let r = lrow.as_ref().expect("left row present").as_ref();
        let Some(s_term) = r.get(*sv) else {
            // 反向点查：?s 未绑定但 ?o 已绑定时按 (g_id, p_ord, o_term) 前缀直查主语
            let DirectRhs::Var(ov) = rhs else {
                return Ok((None, VarMatch::Fallback));
            };
            let Some(o_term) = r.get(*ov) else {
                return Ok((None, VarMatch::Fallback));
            };
            if term_has_lang(o_term) {
                return Ok((None, VarMatch::Fallback));
            }
            if let Some(cursor) = ctx
                .graph
                .open_object_pred_subject_cursor(*g_id, *p_ord, o_term)
            {
                return Ok((
                    None,
                    VarMatch::CursorStreamOwned((*sv).to_string(), cursor, None),
                ));
            }
            let mut first: Option<Term> = None;
            let mut extra: Vec<Term> = Vec::new();
            if !ctx
                .graph
                .for_each_subject_by_ids(*g_id, *p_ord, o_term, &mut |sub| {
                    if first.is_none() {
                        first = Some(sub);
                    } else {
                        extra.push(sub);
                    }
                })
            {
                ctx.check_graph_error()?;
                return Ok((None, VarMatch::Fallback));
            }
            return match first {
                None => Ok((Some(*sv), VarMatch::Empty)),
                Some(t) if extra.is_empty() => Ok((Some(*sv), VarMatch::Single(t))),
                Some(t) => Ok((Some(*sv), VarMatch::Multi(t, extra))),
            };
        };
        if term_has_lang(s_term) {
            return Ok((None, VarMatch::Fallback));
        }
        match rhs {
            DirectRhs::Const(const_o) => {
                match ctx.graph.contains_by_ids(*g_id, *p_ord, s_term, const_o) {
                    Some(found) => {
                        ctx.check_graph_error()?;
                        Ok((None, VarMatch::AlreadyMatched(found)))
                    }
                    None => {
                        ctx.check_graph_error()?;
                        Ok((None, VarMatch::Fallback))
                    }
                }
            }
            DirectRhs::Var(ov) => {
                let existing_opt = r.get(*ov).cloned();
                if let Some(cursor) = ctx
                    .graph
                    .open_subject_pred_object_cursor(*g_id, *p_ord, s_term)
                {
                    return Ok((
                        None,
                        VarMatch::CursorStreamOwned((*ov).to_string(), cursor, existing_opt),
                    ));
                }
                if let Some(existing_o) = existing_opt.as_ref() {
                    if !term_has_lang(existing_o) {
                        return match ctx.graph.contains_by_ids(*g_id, *p_ord, s_term, existing_o) {
                            Some(found) => {
                                ctx.check_graph_error()?;
                                Ok((None, VarMatch::AlreadyMatched(found)))
                            }
                            None => {
                                ctx.check_graph_error()?;
                                Ok((None, VarMatch::Fallback))
                            }
                        };
                    }
                    let mut matched = false;
                    if !ctx
                        .graph
                        .for_each_object_by_ids(*g_id, *p_ord, s_term, &mut |o_term| {
                            if term_same_term(existing_o, &o_term) {
                                matched = true;
                            }
                        })
                    {
                        ctx.check_graph_error()?;
                        return Ok((None, VarMatch::Fallback));
                    }
                    return Ok((None, VarMatch::AlreadyMatched(matched)));
                }
                let mut first: Option<Term> = None;
                let mut extra: Vec<Term> = Vec::new();
                if !ctx
                    .graph
                    .for_each_object_by_ids(*g_id, *p_ord, s_term, &mut |o_term| {
                        if first.is_none() {
                            first = Some(o_term);
                        } else {
                            extra.push(o_term);
                        }
                    })
                {
                    ctx.check_graph_error()?;
                    return Ok((None, VarMatch::Fallback));
                }
                match first {
                    None => Ok((Some(*ov), VarMatch::Empty)),
                    Some(t) if extra.is_empty() => Ok((Some(*ov), VarMatch::Single(t))),
                    Some(t) => Ok((Some(*ov), VarMatch::Multi(t, extra))),
                }
            }
        }
    })();
    let (target_var_opt, vm) = var_match_or_const?;
    if matches!(vm, VarMatch::Fallback) {
        return Ok(false);
    }
    match vm {
        VarMatch::Fallback => unreachable!(),
        VarMatch::CursorStreamOwned(tv, cursor, existing) => {
            stream_cursor_direct(lrow, &tv, cursor, existing, keep_unmatched, ctx, &mut emit)
        }
        VarMatch::AlreadyMatched(found) => {
            ctx.check_graph_error()?;
            if found || keep_unmatched {
                ctx.row_checkpoint()?;
                emit(lrow.take().expect("left row present").into_bindings());
            } else {
                let _ = lrow.take();
            }
            Ok(true)
        }
        VarMatch::Empty => {
            ctx.check_graph_error()?;
            if keep_unmatched {
                ctx.row_checkpoint()?;
                emit(lrow.take().expect("left row present").into_bindings());
            } else {
                let _ = lrow.take();
            }
            Ok(true)
        }
        VarMatch::Single(o_term) => {
            ctx.check_graph_error()?;
            let tv = target_var_opt.expect("target var present");
            ctx.row_checkpoint()?;
            let mut row = lrow.take().expect("left row present").into_bindings();
            row.insert(tv.to_string(), o_term);
            emit(row);
            Ok(true)
        }
        VarMatch::Multi(first_t, extra) => {
            ctx.check_graph_error()?;
            let tv = target_var_opt.expect("target var present");
            ctx.row_checkpoint()?;
            let mut row0 = lrow.as_ref().expect("left row present").clone_bindings();
            row0.insert(tv.to_string(), first_t);
            emit(row0);
            let last_idx = extra.len() - 1;
            for (idx, o_term) in extra.into_iter().enumerate() {
                ctx.row_checkpoint()?;
                let mut row = if idx == last_idx {
                    lrow.take().expect("left row present").into_bindings()
                } else {
                    lrow.as_ref().expect("left row present").clone_bindings()
                };
                row.insert(tv.to_string(), o_term);
                emit(row);
            }
            Ok(true)
        }
    }
}

fn stream_cursor_direct<G: Graph>(
    lrow: &mut Option<join::LeftRow<'_>>,
    tv: &str,
    cursor: rena_storage::TermCursor,
    existing: Option<Term>,
    keep_unmatched: bool,
    ctx: &ExecCtx<'_, G>,
    emit: &mut impl FnMut(Bindings),
) -> Result<bool, ExprError> {
    let mut prev: Option<Term> = None;
    for item in cursor {
        let term = item.map_err(ExprError::from_storage)?;
        ctx.tick_checkpoint()?;
        if let Some(ref expected) = existing {
            if term_same_term(expected, &term) {
                ctx.check_graph_error()?;
                ctx.row_checkpoint()?;
                emit(lrow.take().expect("left row present").into_bindings());
                return Ok(true);
            }
            continue;
        }
        if let Some(p) = prev.replace(term) {
            ctx.row_checkpoint()?;
            let mut row = lrow.as_ref().expect("left row present").clone_bindings();
            row.insert(tv.to_string(), p);
            emit(row);
        }
    }
    ctx.check_graph_error()?;
    if existing.is_some() {
        if keep_unmatched {
            ctx.row_checkpoint()?;
            emit(lrow.take().expect("left row present").into_bindings());
        } else {
            let _ = lrow.take();
        }
        return Ok(true);
    }
    match prev {
        Some(last_t) => {
            ctx.row_checkpoint()?;
            let mut row = lrow.take().expect("left row present").into_bindings();
            row.insert(tv.to_string(), last_t);
            emit(row);
        }
        None => {
            if keep_unmatched {
                ctx.row_checkpoint()?;
                emit(lrow.take().expect("left row present").into_bindings());
            } else {
                let _ = lrow.take();
            }
        }
    }
    Ok(true)
}

#[inline]
fn physical_try_probe_wrapper<G: Graph>(
    lrow: &mut Option<join::LeftRow<'_>>,
    probe: &PreparedRightProbe<'_>,
    ctx: &ExecCtx<'_, G>,
    emit: impl FnMut(Bindings),
) -> Result<bool, ExprError> {
    try_probe_direct_row(lrow, probe, false, ctx, emit)
}

pub(crate) fn execute_scan<G: Graph>(
    pat: &TriplePattern,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
    bound: Option<&Bindings>,
    cap: Option<usize>,
) -> Result<Vec<Bindings>, ExprError> {
    execute_scan_guarded(pat, graph, ctx, bound, cap).map(|t| t.rows)
}

fn try_execute_orderby_inline_tracked<G: Graph>(
    input: &PhysicalOp,
    conditions: &[(Expr, bool)],
    ctx: &ExecCtx<'_, G>,
) -> Result<Option<TrackedRows>, ExprError> {
    if conditions.len() != 1 {
        return Ok(None);
    }
    let Expr::Variable(v) = &conditions[0].0 else {
        return Ok(None);
    };
    let (pattern, graph, constraints, residual, filter_graph) = match input {
        PhysicalOp::IndexScan { pattern, graph } => (pattern, graph, [].as_slice(), None, graph),
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            target_var,
            constraints,
            residual,
            filter_graph,
        } if target_var == &v.0 => (
            pattern,
            graph,
            constraints.as_slice(),
            residual.as_ref(),
            filter_graph,
        ),
        _ => return Ok(None),
    };
    if eligible_single_pred_object_scan(pattern).is_none_or(|(_, o_var)| o_var != v.0) {
        return Ok(None);
    }
    if !ctx.graph.supports_inline_ordered_scalars() {
        return Ok(None);
    }
    let PredicatePat::Iri(pred_iri) = &pattern.p else {
        return Ok(None);
    };
    let g_opt = match ctx.concrete_target_graph(graph) {
        ConcreteGraph::Single(g_opt) => g_opt,
        ConcreteGraph::Empty => {
            ctx.check_graph_error()?;
            return Ok(Some(TrackedRows::untracked(Vec::new())));
        }
        ConcreteGraph::Complex => return Ok(None),
    };
    let (g_id, p_ord) = match ctx
        .graph
        .resolve_graph_pred_ids(g_opt, &NamedNode::new(pred_iri.as_str()))
    {
        rena_storage::ResolvedGraphPred::Found(g_id, p_ord) => (g_id, p_ord),
        rena_storage::ResolvedGraphPred::NotFound => {
            ctx.check_graph_error()?;
            return Ok(Some(TrackedRows::untracked(Vec::new())));
        }
        rena_storage::ResolvedGraphPred::Unsupported => return Ok(None),
    };
    let Some(tags) = ctx.graph.inspect_pred_object_tags(g_id, p_ord) else {
        ctx.check_graph_error()?;
        return Ok(None);
    };
    if tags.is_empty() {
        ctx.check_graph_error()?;
        return Ok(Some(TrackedRows::untracked(Vec::new())));
    }
    let Some(asc) = inline_order_whitelist(tags, conditions, &v.0) else {
        return Ok(None);
    };
    let segments = crate::exec::range_pushdown::compile_constraints(constraints, tags);
    if segments.outer.is_empty() {
        ctx.check_graph_error()?;
        return Ok(Some(TrackedRows::untracked(Vec::new())));
    }
    let Some(mut stream) =
        OrderedRangeStream::open(ctx.graph, g_id, p_ord, &segments.outer, tags, !asc, true)?
    else {
        ctx.check_graph_error()?;
        return Ok(None);
    };
    let fctx = ctx.with_active_graph(filter_graph);
    let mut scan_mem = MemoryScopeGuard::new();
    let track_mem = scan_mem.has_lease();
    let mut rows = Vec::new();
    while let Some((s_id, o_id)) = stream.next_pair()? {
        ctx.tick_checkpoint()?;
        let Some(o_term) = ctx
            .graph
            .decode_term_id(o_id)
            .map_err(ExprError::from_storage)?
        else {
            return Err(ExprError::Storage(format!(
                "missing decoded object TermId {o_id:#x} in OrderBy inline scan"
            )));
        };
        let Some(s_term) = ctx
            .graph
            .decode_term_id(s_id)
            .map_err(ExprError::from_storage)?
        else {
            return Err(ExprError::Storage(format!(
                "missing decoded subject TermId {s_id:#x} in OrderBy inline scan"
            )));
        };
        let mut row: Bindings = HashMap::with_capacity(2);
        if !bind_pat_owned(&pattern.s, s_term, &mut row, None) {
            continue;
        }
        if !bind_pat_owned(&pattern.o, o_term, &mut row, None) {
            continue;
        }
        if !segments.is_in_inner(o_id) {
            let mut ok = true;
            for c in constraints {
                if !eval_filter(&c.expr, &row, &fctx)? {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
        }
        if let Some(res) = residual {
            if !eval_filter(res, &row, &fctx)? {
                continue;
            }
        }
        ctx.row_checkpoint()?;
        if track_mem {
            scan_mem.charge(estimate_bindings_bytes(&row))?;
        }
        rows.push(row);
    }
    ctx.check_graph_error()?;
    scan_mem.flush_pending()?;
    Ok(Some(TrackedRows::new(rows, scan_mem)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_range_scan_guarded<G: Graph>(
    pattern: &TriplePattern,
    graph: &GraphName,
    constraints: &[crate::exec::range_pushdown::ScalarRangeConstraint],
    residual: Option<&Expr>,
    filter_graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
    bound: Option<&Bindings>,
    cap: Option<usize>,
) -> Result<TrackedRows, ExprError> {
    let fctx = ctx.with_active_graph(filter_graph);
    let eval_row_filters = |row: &Bindings| -> Result<bool, ExprError> {
        for c in constraints {
            if !eval_filter(&c.expr, row, &fctx)? {
                return Ok(false);
            }
        }
        if let Some(res) = residual {
            if !eval_filter(res, row, &fctx)? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let fallback = || -> Result<TrackedRows, ExprError> {
        let TrackedRows { rows, mut mem } = execute_scan_guarded(pattern, graph, ctx, bound, None)?;
        let track = mem.has_lease();
        let mut out = Vec::new();
        for row in rows {
            if eval_row_filters(&row)? {
                out.push(row);
                if cap.is_some_and(|c| out.len() >= c) {
                    break;
                }
            }
        }
        if track {
            mem.adjust_to(estimate_rows_bytes(&out))?;
        }
        Ok(TrackedRows::new(out, mem))
    };

    if bound.is_some() || !ctx.graph.supports_inline_ordered_scalars() {
        return fallback();
    }
    let PredicatePat::Iri(pred_iri) = &pattern.p else {
        return fallback();
    };
    let g_opt = match ctx.concrete_target_graph(graph) {
        ConcreteGraph::Single(g_opt) => g_opt,
        ConcreteGraph::Empty => {
            ctx.check_graph_error()?;
            return Ok(TrackedRows::untracked(Vec::new()));
        }
        ConcreteGraph::Complex => return fallback(),
    };
    let (g_id, p_ord) = match ctx
        .graph
        .resolve_graph_pred_ids(g_opt, &NamedNode::new(pred_iri.as_str()))
    {
        rena_storage::ResolvedGraphPred::Found(g_id, p_ord) => (g_id, p_ord),
        rena_storage::ResolvedGraphPred::NotFound => {
            ctx.check_graph_error()?;
            return Ok(TrackedRows::untracked(Vec::new()));
        }
        rena_storage::ResolvedGraphPred::Unsupported => return fallback(),
    };
    let Some(tags) = ctx.graph.inspect_pred_object_tags(g_id, p_ord) else {
        ctx.check_graph_error()?;
        return fallback();
    };
    if tags.is_empty() {
        ctx.check_graph_error()?;
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let segments = crate::exec::range_pushdown::compile_constraints(constraints, tags);
    if segments.outer.is_empty() {
        ctx.check_graph_error()?;
        return Ok(TrackedRows::untracked(Vec::new()));
    }
    let Some(cursor) =
        ctx.graph
            .open_pred_object_range_cursor(g_id, p_ord, segments.outer.clone(), false)
    else {
        ctx.check_graph_error()?;
        return fallback();
    };

    let mut scan_mem = MemoryScopeGuard::new();
    let track_mem = scan_mem.has_lease();
    let mut rows = match cap {
        Some(c) => Vec::with_capacity(c.min(1024)),
        None => Vec::new(),
    };
    for item in cursor {
        ctx.tick_checkpoint()?;
        let (s_id, o_id) = item.map_err(ExprError::from_storage)?;
        let Some(o_term) = ctx
            .graph
            .decode_term_id(o_id)
            .map_err(ExprError::from_storage)?
        else {
            return Err(ExprError::Storage(format!(
                "missing decoded object TermId {o_id:#x} during IndexRangeScan"
            )));
        };
        let Some(s_term) = ctx
            .graph
            .decode_term_id(s_id)
            .map_err(ExprError::from_storage)?
        else {
            return Err(ExprError::Storage(format!(
                "missing decoded subject TermId {s_id:#x} during IndexRangeScan"
            )));
        };
        let mut row: Bindings = HashMap::with_capacity(2);
        if !bind_pat_owned(&pattern.s, s_term, &mut row, None) {
            continue;
        }
        if !bind_pat_owned(&pattern.o, o_term, &mut row, None) {
            continue;
        }
        if !segments.is_in_inner(o_id) {
            let mut ok = true;
            for c in constraints {
                if !eval_filter(&c.expr, &row, &fctx)? {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
        }
        if let Some(res) = residual {
            if !eval_filter(res, &row, &fctx)? {
                continue;
            }
        }
        ctx.row_checkpoint()?;
        if track_mem {
            scan_mem.charge(estimate_bindings_bytes(&row))?;
        }
        rows.push(row);
        if cap.is_some_and(|c| rows.len() >= c) {
            ctx.check_graph_error()?;
            scan_mem.flush_pending()?;
            return Ok(TrackedRows::new(rows, scan_mem));
        }
    }
    ctx.check_graph_error()?;
    scan_mem.flush_pending()?;
    Ok(TrackedRows::new(rows, scan_mem))
}

pub(crate) fn execute_scan_guarded<G: Graph>(
    pat: &TriplePattern,
    graph: &GraphName,
    ctx: &ExecCtx<'_, G>,
    bound: Option<&Bindings>,
    cap: Option<usize>,
) -> Result<TrackedRows, ExprError> {
    // 谓语位：具名 IRI 恒下推；变量谓语（解析器编码为 PathExpr::Iri("?v") 占位，
    // T6 前约定）绑定 quad.p；复杂属性路径执行是 T6，v1 返回空
    let (p_filter, p_var) = match &pat.p {
        PredicatePat::Iri(s) => (Some(NamedNode::new(s.clone())), None),
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => {
            let var = &v[1..];
            match bound.and_then(|b| b.get(var)) {
                // 谓语已绑定 → 原样下推（绑定到非 IRI 则非法，无匹配）
                Some(Term::NamedNode(n)) => (Some(n.clone()), None),
                Some(_) => return Ok(TrackedRows::untracked(Vec::new())),
                None => (None, Some(var.to_string())),
            }
        }
        // 复杂属性路径由 plan_pattern 路由 PathScan（T6），此分支为防御性兜底
        // （直达 execute_scan 的调用方理论上不应拿到 Path 谓语）
        PredicatePat::Path(_) => return Ok(TrackedRows::untracked(Vec::new())),
    };
    let s_filter = subject_filter(&pat.s, bound);
    let o_filter = object_filter(&pat.o, bound);
    let graph_var_count = usize::from(matches!(
        graph,
        GraphName::Variable(_) | GraphName::Enumerate { backfill: Some(_) }
    ));
    let row_cap = graph_var_count
        + usize::from(p_var.is_some())
        + count_termpat_vars(&pat.s)
        + count_termpat_vars(&pat.o);
    let mut scan_mem = MemoryScopeGuard::new();
    let track_mem = scan_mem.has_lease();
    let mut rows = match cap {
        Some(c) => Vec::with_capacity(c.min(1024)),
        None => Vec::new(),
    };
    match graph {
        GraphName::Default => {
            for quad in ctx.default_view_quads_capped(
                s_filter.as_ref(),
                p_filter.as_ref(),
                o_filter.as_ref(),
                cap,
            ) {
                let prev_len = rows.len();
                push_scan_row(pat, &p_var, quad, None, bound, row_cap, &mut rows);
                if track_mem && rows.len() > prev_len {
                    scan_mem.charge(estimate_bindings_bytes(rows.last().unwrap()))?;
                }
                ctx.row_checkpoint()?;
                if cap.is_some_and(|c| rows.len() >= c) {
                    ctx.check_graph_error()?;
                    scan_mem.flush_pending()?;
                    return Ok(TrackedRows::new(rows, scan_mem));
                }
            }
        }
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            if !ctx.graph_in_dataset(gn) {
                return Ok(TrackedRows::untracked(Vec::new()));
            }
            for quad in ctx.graph.quads_in_graph(
                gn,
                s_filter.as_ref(),
                p_filter.as_ref(),
                o_filter.as_ref(),
            ) {
                let prev_len = rows.len();
                push_scan_row(pat, &p_var, quad, None, bound, row_cap, &mut rows);
                if track_mem && rows.len() > prev_len {
                    scan_mem.charge(estimate_bindings_bytes(rows.last().unwrap()))?;
                }
                ctx.row_checkpoint()?;
                if cap.is_some_and(|c| rows.len() >= c) {
                    ctx.check_graph_error()?;
                    scan_mem.flush_pending()?;
                    return Ok(TrackedRows::new(rows, scan_mem));
                }
            }
        }
        GraphName::Variable(gvar) => {
            let graphs: Vec<NamedNode> = match bound.and_then(|b| b.get(&gvar.0)) {
                Some(Term::NamedNode(n)) => vec![n.clone()],
                Some(_) => return Ok(TrackedRows::untracked(Vec::new())),
                None => ctx.dataset_named_graphs().into_iter().cloned().collect(),
            };
            for gn in graphs {
                if !ctx.graph_in_dataset(&gn) {
                    continue;
                }
                for quad in ctx.graph.quads_in_graph(
                    &gn,
                    s_filter.as_ref(),
                    p_filter.as_ref(),
                    o_filter.as_ref(),
                ) {
                    let prev_len = rows.len();
                    push_scan_row(
                        pat,
                        &p_var,
                        quad,
                        Some((gvar.0.as_str(), &gn)),
                        bound,
                        row_cap,
                        &mut rows,
                    );
                    if track_mem && rows.len() > prev_len {
                        scan_mem.charge(estimate_bindings_bytes(rows.last().unwrap()))?;
                    }
                    ctx.row_checkpoint()?;
                    if cap.is_some_and(|c| rows.len() >= c) {
                        ctx.check_graph_error()?;
                        scan_mem.flush_pending()?;
                        return Ok(TrackedRows::new(rows, scan_mem));
                    }
                }
            }
        }
        GraphName::Enumerate { backfill } => {
            for gn in ctx.dataset_named_graphs() {
                if !ctx.graph_in_dataset(gn) {
                    continue;
                }
                for quad in ctx.graph.quads_in_graph(
                    gn,
                    s_filter.as_ref(),
                    p_filter.as_ref(),
                    o_filter.as_ref(),
                ) {
                    let prev_len = rows.len();
                    push_scan_row(
                        pat,
                        &p_var,
                        quad,
                        backfill.as_ref().map(|h| (h.0.as_str(), gn)),
                        bound,
                        row_cap,
                        &mut rows,
                    );
                    if track_mem && rows.len() > prev_len {
                        scan_mem.charge(estimate_bindings_bytes(rows.last().unwrap()))?;
                    }
                    if cap.is_some_and(|c| rows.len() >= c) {
                        ctx.check_graph_error()?;
                        scan_mem.flush_pending()?;
                        return Ok(TrackedRows::new(rows, scan_mem));
                    }
                }
            }
        }
    }
    ctx.check_graph_error()?;
    scan_mem.flush_pending()?;
    Ok(TrackedRows::new(rows, scan_mem))
}

fn count_termpat_vars(pat: &TermPat) -> usize {
    match pat {
        TermPat::Var(_) => 1,
        TermPat::TripleTerm(tt) => {
            count_termpat_vars(&tt.s) + count_termpat_vars(&tt.p) + count_termpat_vars(&tt.o)
        }
        _ => 0,
    }
}

/// 扫描行绑定：s/p/o 与模式做一致性检查（join 核心），可选绑定图变量
/// （GRAPH ?g 子句逐图枚举时由调用方传入当前图名）
fn push_scan_row(
    pat: &TriplePattern,
    p_var: &Option<String>,
    quad: Quad,
    graph_bind: Option<(&str, &NamedNode)>,
    bound: Option<&Bindings>,
    row_cap: usize,
    rows: &mut Vec<Bindings>,
) {
    let mut row: Bindings = HashMap::with_capacity(row_cap);
    if let Some((var, gn)) = graph_bind {
        row.insert(var.to_string(), Term::NamedNode(gn.clone()));
    }
    let Quad { s, p, o, .. } = quad;
    if !bind_pat_owned(&pat.s, s, &mut row, bound) {
        return;
    }
    if let Some(v) = p_var {
        row.insert(v.clone(), Term::NamedNode(p));
    }
    if !bind_pat_owned(&pat.o, o, &mut row, bound) {
        return;
    }
    rows.push(row);
}

fn bind_pat_owned(pat: &TermPat, t: Term, row: &mut Bindings, bound: Option<&Bindings>) -> bool {
    match pat {
        TermPat::Var(v) => {
            if let Some(existing) = bound.and_then(|b| b.get(v)).or_else(|| row.get(v)) {
                term_same_term(existing, &t)
            } else {
                row.insert(v.clone(), t);
                true
            }
        }
        _ => bind_pat(pat, &t, row, bound),
    }
}

/// 绑定/一致性检查：变量先在 bound（外层左行）再在本行查重——已绑定则要求
/// Term 相等（join 核心），未绑定则写入本行；常量项校验与 Term 相等
fn bind_pat(pat: &TermPat, t: &Term, row: &mut Bindings, bound: Option<&Bindings>) -> bool {
    match pat {
        TermPat::Var(v) => {
            if let Some(existing) = bound.and_then(|b| b.get(v)).or_else(|| row.get(v)) {
                term_same_term(existing, t)
            } else {
                row.insert(v.clone(), t.clone());
                true
            }
        }
        TermPat::Iri(i) => matches!(t, Term::NamedNode(n) if n.0 == *i),
        TermPat::Literal(lex, dt, lang, dir) => {
            matches!(t, Term::Literal(l) if pat_literal_eq(lex, dt, lang, *dir, l))
        }
        // 批 Q1（ADR-Q2）：triple term 模式项——结构递归匹配（成员复用本函数）
        TermPat::TripleTerm(tt) => match t {
            Term::Triple(inner) => {
                let p_term = Term::NamedNode(NamedNode::new(inner.p.0.as_str()));
                bind_pat(&tt.s, inner.s(), row, bound)
                    && bind_pat(&tt.p, &p_term, row, bound)
                    && bind_pat(&tt.o, inner.o(), row, bound)
            }
            _ => false,
        },
        // Reified 项经 translate 期脱糖为 reifies join BGP（批 Q1 T3）——
        // 匹配位不应出现（防御 false）
        TermPat::Reified(_) => false,
        // 已知偏差同 legacy：`_:b` 按常量匹配是 v1 简化（SPARQL 1.1 规定 BlankNode 模式
        // 应为匿名变量）。存储 bnode 标签与查询标签分属不同作用域，常量匹配几乎恒返回空。
        // 根治：BlankNode 模式映射 fresh var 参与 join（后续批次）。
        TermPat::BlankNode(b) => matches!(t, Term::BlankNode(x) if x == b),
    }
}

/// FILTER 求值：EBV §17.2.2 全规则（B-M-4）——值类型错误（含 EBV 类型错误）
/// 按 FILTER 语义行被过滤（现行为）；`UnknownFunction` 查询级静态性错误向上
/// 传播（ADR-J1，M-5 可观测红）
pub(crate) fn eval_filter<G: Graph>(
    e: &Expr,
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<bool, ExprError> {
    ctx.tick_checkpoint()?;
    match eval_expr(e, row, ctx) {
        Ok(t) => Ok(ebv(&t).unwrap_or(false)),
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(false),
    }
}

/// 三值逻辑真值态（§17.2，批 Q2 / ADR-Q2-3，Debt #6）：And/Or 操作数三态——
/// 值错误（含 EBV 类型错误）参与真值表查表，不再被 eval_filter 吞为 false
enum Tri {
    True,
    False,
    Err,
}

/// And/Or 操作数三态求值：EBV true/false → True/False；值类型错误 → Err 态
/// （查表面）；静态错误（UnknownFunction/ResourceLimit）照旧传播
fn eval_tri<G: Graph>(e: &Expr, row: &Bindings, ctx: &ExecCtx<'_, G>) -> Result<Tri, ExprError> {
    match eval_expr(e, row, ctx) {
        Ok(t) => match ebv(&t) {
            Ok(true) => Ok(Tri::True),
            Ok(false) => Ok(Tri::False),
            Err(e) if e.is_static() => Err(e),
            Err(_) => Ok(Tri::Err),
        },
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(Tri::Err),
    }
}

/// 表达式求值（SPARQL 1.1 §17.4 内置函数库全集 + cast 6；批 J T1，ADR-J1/J2/J3）。
/// 两分层错误：`UnknownFunction` 查询级静态性错误（catch-all 由 v1 的静默 None
/// 改造为报错，Debt #48 清偿）；值类型错误在调用点按现状回落。
pub(crate) fn eval_expr<G: Graph>(
    e: &Expr,
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<Term, ExprError> {
    use crate::algebra::Expr as E;
    match e {
        E::Variable(v) => row
            .get(&v.0)
            .cloned()
            .ok_or_else(|| ExprError::Value(format!("unbound variable ?{}", v.0))),
        E::Term(t) => Ok(t.clone()),
        E::Eq(a, b) => Ok(bool_term(term_value_eq(
            &eval_expr(a, row, ctx)?,
            &eval_expr(b, row, ctx)?,
        ))),
        E::Ne(a, b) => Ok(bool_term(!term_value_eq(
            &eval_expr(a, row, ctx)?,
            &eval_expr(b, row, ctx)?,
        ))),
        E::Lt(a, b) => {
            let ord = cmp_terms(&eval_expr(a, row, ctx)?, &eval_expr(b, row, ctx)?)
                .ok_or_else(|| value_err("incomparable terms"))?;
            Ok(bool_term(ord == std::cmp::Ordering::Less))
        }
        E::Le(a, b) => {
            let ord = cmp_terms(&eval_expr(a, row, ctx)?, &eval_expr(b, row, ctx)?)
                .ok_or_else(|| value_err("incomparable terms"))?;
            Ok(bool_term(ord != std::cmp::Ordering::Greater))
        }
        E::Gt(a, b) => {
            let ord = cmp_terms(&eval_expr(a, row, ctx)?, &eval_expr(b, row, ctx)?)
                .ok_or_else(|| value_err("incomparable terms"))?;
            Ok(bool_term(ord == std::cmp::Ordering::Greater))
        }
        E::Ge(a, b) => {
            let ord = cmp_terms(&eval_expr(a, row, ctx)?, &eval_expr(b, row, ctx)?)
                .ok_or_else(|| value_err("incomparable terms"))?;
            Ok(bool_term(ord != std::cmp::Ordering::Less))
        }
        // §17.2 三值真值表（批 Q2 / ADR-Q2-3，Debt #6）：双操作数三态求值后查表——
        // error 参与不吞没（error&&false=false、error||true=true、true&&error=error
        // 等）；表达式无副作用，短路摘除安全；静态错误照旧传播
        E::And(a, b) => {
            let (x, y) = (eval_tri(a, row, ctx)?, eval_tri(b, row, ctx)?);
            match (x, y) {
                (Tri::False, _) | (_, Tri::False) => Ok(bool_term(false)),
                (Tri::True, Tri::True) => Ok(bool_term(true)),
                _ => Err(value_err("AND operand evaluation error")),
            }
        }
        E::Or(a, b) => {
            let (x, y) = (eval_tri(a, row, ctx)?, eval_tri(b, row, ctx)?);
            match (x, y) {
                (Tri::True, _) | (_, Tri::True) => Ok(bool_term(true)),
                (Tri::False, Tri::False) => Ok(bool_term(false)),
                _ => Err(value_err("OR operand evaluation error")),
            }
        }
        E::Not(a) => {
            // NOT（§17.4.1.7 fn:not(EBV(arg))）：EBV 类型错误（IRI / dateTime 等
            // 非布尔数值字符串字面量 / lang 字面量 / 非法 boolean 词法）须传播——
            // BIND/COALESCE 上下文表现为不绑定/回落下一候选，不得经 eval_filter
            // 吞成 false（批 J T5 评审 M-2，not-not 锚：`!!?v` 对 dateTime/"a"@en/
            // "z"^^xsd:boolean/:a 行 ebv 须 unbound——修复前 !错误→true、!!→false
            // 错误绑入 ebv）
            let t = eval_expr(a, row, ctx)?;
            Ok(bool_term(!ebv(&t)?))
        }
        E::Add(a, b) => arith_num(
            eval_expr(a, row, ctx)?,
            eval_expr(b, row, ctx)?,
            ArithOp::Add,
        )
        .ok_or_else(|| ExprError::Value("arithmetic error (add)".into())),
        E::Sub(a, b) => arith_num(
            eval_expr(a, row, ctx)?,
            eval_expr(b, row, ctx)?,
            ArithOp::Sub,
        )
        .ok_or_else(|| ExprError::Value("arithmetic error (sub)".into())),
        E::Mul(a, b) => arith_num(
            eval_expr(a, row, ctx)?,
            eval_expr(b, row, ctx)?,
            ArithOp::Mul,
        )
        .ok_or_else(|| ExprError::Value("arithmetic error (mul)".into())),
        // 除法：整数相除亦产 xsd:decimal（op:numeric-divide 运算符映射）；
        // 任一侧 double → double f64 通道；除零 → 值类型错误（EBV 错误/不绑定）。
        // 批 Q2：精确族走 Decimal 精确除法（可除尽精确 / 不可除尽 DIV_SCALE=34 位
        // half-even——旧 f64 通道精度面收口）
        E::Div(a, b) => {
            let (x, y) = (eval_expr(a, row, ctx)?, eval_expr(b, row, ctx)?);
            let (Some(nx), Some(ny)) = (term_as_num(&x), term_as_num(&y)) else {
                return Err(ExprError::Value(
                    "division requires numeric operands".into(),
                ));
            };
            if nx.family == NumFamily::Dbl || ny.family == NumFamily::Dbl {
                if ny.value.as_f64() == 0.0 {
                    return Err(ExprError::Value("division by zero".into()));
                }
                return Ok(num_term(
                    nx.value.as_f64() / ny.value.as_f64(),
                    NumFamily::Dbl,
                ));
            }
            let (ex, ey) = (exact_of(&nx.value), exact_of(&ny.value));
            match ex.div(ey) {
                Some(r) => Ok(exact_term(r, NumFamily::Dec)),
                None => Err(ExprError::Value("division by zero".into())),
            }
        }
        E::FunctionCall { iri, args } => eval_function(iri, args, row, ctx),
        // EXISTS/NOT EXISTS：内嵌模式执行后与当前行兼容判定（v1 近似：以兼容行
        // 存在性替代完整代入语义——substitute 边角（模式内 BIND 遮蔽外层变量）留 T2）
        E::Exists(p) => Ok(bool_term(exists_match(p, row, ctx)?)),
        E::NotExists(p) => Ok(bool_term(!exists_match(p, row, ctx)?)),
    }
}

/// 内置函数分发表（SPARQL 1.1 §17.4 全集 + cast 6；批 J T1）。
/// 裸名函数由 parser 统一大写（STR/UCASE/REGEX…），前缀名展开为完整 IRI
/// （xsd:T() cast 形态）；未知函数 → `Err(UnknownFunction)`（查询级静态性错误）。
fn eval_function<G: Graph>(
    iri: &NamedNode,
    args: &[Expr],
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<Term, ExprError> {
    let f = iri.0.as_str();
    match f {
        // ================= 既有 5 函数（语义零变化，回归锁） =================
        // IN / NOT IN 列表成员判定（parser 脱糖为函数调用；成员按 Term 相等；
        // 列表项值类型错误 → 视为不匹配，现行为）
        "IN" | "NOT_IN" => {
            let v = eval_expr(
                args.first()
                    .ok_or_else(|| ExprError::Value("IN requires an argument".into()))?,
                row,
                ctx,
            )?;
            let mut found = false;
            for a in &args[1..] {
                match eval_expr(a, row, ctx) {
                    Ok(t) => {
                        if term_same_term(&t, &v) {
                            found = true;
                            break;
                        }
                    }
                    Err(e) if e.is_static() => return Err(e),
                    Err(_) => {}
                }
            }
            Ok(bool_term(if f == "IN" { found } else { !found }))
        }
        // DATATYPE(?l)：返回字面量的 datatype IRI（无 datatype → xsd:string，RDF 1.1；
        // lang 字面量 → rdf:langString，SPARQL 1.1 §17.4.2.4——批 J T5 修正，
        // 1.2 套件 rdf11#langstring-datatype 锚）
        "DATATYPE" => {
            let t = eval_expr(
                args.first()
                    .ok_or_else(|| value_err("DATATYPE requires an argument"))?,
                row,
                ctx,
            )?;
            match t {
                Term::Literal(l) => {
                    // 批 P（ADR-P1）：dir 置位 → rdf:dirLangString（RDF 1.2 语义；
                    // lang-basedir#datatype 锚）；lang 置位 → rdf:langString（1.1）
                    let dt = if l.dir.is_some() {
                        rena_rdf::term::RDF_DIR_LANG_STRING.to_string()
                    } else if l.lang.is_some() {
                        rena_rdf::term::RDF_LANG_STRING.to_string()
                    } else {
                        l.datatype.map(|d| d.0).unwrap_or_else(|| XSD_STRING.into())
                    };
                    Ok(Term::NamedNode(NamedNode::new(dt)))
                }
                _ => Err(value_err("DATATYPE requires a literal")),
            }
        }
        // COALESCE(e1, e2, ...)：首个求值成功（绑定）的参数；值类型错误回落
        // 下一候选（回归锁）；UnknownFunction 传播
        "COALESCE" => {
            for a in args {
                match eval_expr(a, row, ctx) {
                    Ok(t) => return Ok(t),
                    Err(e) if e.is_static() => return Err(e),
                    Err(_) => {}
                }
            }
            Err(value_err("COALESCE: no successful argument"))
        }
        // STR(?t)：IRI/字面量 → 字符串字面量（无 datatype，RDF 1.1 simple literal）
        "STR" => {
            let t = eval_expr(
                args.first()
                    .ok_or_else(|| value_err("STR requires an argument"))?,
                row,
                ctx,
            )?;
            let lex = match t {
                Term::NamedNode(n) => n.0,
                Term::Literal(l) => l.lexical,
                // 批 Q1：triple term 规范词法 <<( s p o )>>
                Term::Triple(tt) => triple_canonical(tt.as_ref()),
                _ => return Err(value_err("STR requires IRI or literal")),
            };
            Ok(str_lit(lex, None))
        }
        // BOUND(?v)：变量在当前行是否绑定
        "BOUND" => match args.first() {
            Some(Expr::Variable(v)) => Ok(bool_term(row.contains_key(&v.0))),
            _ => Err(value_err("BOUND requires a variable")),
        },

        // ================= cast 6（ADR-J1 分层 4；dateTime 不占名额，ADR-J3） =================
        XSD_INTEGER => cast_integer(&eval_arg(args, 0, f, row, ctx)?),
        XSD_STRING => cast_string(&eval_arg(args, 0, f, row, ctx)?),
        XSD_BOOLEAN => cast_boolean(&eval_arg(args, 0, f, row, ctx)?),
        XSD_DECIMAL => cast_decimal(&eval_arg(args, 0, f, row, ctx)?),
        XSD_DOUBLE => cast_float_like(&eval_arg(args, 0, f, row, ctx)?, XSD_DOUBLE),
        XSD_FLOAT => cast_float_like(&eval_arg(args, 0, f, row, ctx)?, XSD_FLOAT),

        // ================= 字符串族（15） =================
        // STRLEN：字符（码点）数（functions#length01/length01-non-bmp）
        "STRLEN" => {
            let s = str_arg_ev(args, 0, f, row, ctx)?;
            Ok(int_literal(s.chars().count() as i64))
        }
        // SUBSTR(str, start [, len])：XPath fn:substring 三形态，1-based 字符位。
        // 批 J T1 评审修复（C-1/A-M-3/B-M-7）：单参不再越界索引（args.get(1)
        // 缺参 → 值类型错误，不变量 8 错误返回不 panic）；NaN 起点/长度按
        // F&O 返回空串；起止 i64 运算 saturating（i64::MAX 长度不溢出）
        "SUBSTR" => {
            let t0 = eval_arg(args, 0, f, row, ctx)?;
            let s = str_arg(&t0)?.to_string();
            let start = num_arg(
                args.get(1)
                    .ok_or_else(|| value_err("SUBSTR requires a start argument"))?,
                row,
                ctx,
            )?;
            let len = if args.len() > 2 {
                Some(num_arg(&args[2], row, ctx)?)
            } else {
                None
            };
            Ok(str_lit(
                xpath_substring(&s, start, len),
                lang_of(&t0).as_deref(),
            ))
        }
        // UCASE/LCASE：Unicode 大小写；lang 保留（functions#ucase01/lcase01）
        "UCASE" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            let Term::Literal(l) = &t else {
                return Err(value_err("UCASE requires a string literal"));
            };
            if l.datatype.is_some() {
                return Err(value_err("UCASE requires a string literal"));
            }
            Ok(str_lit(l.lexical.to_uppercase(), l.lang.as_deref()))
        }
        "LCASE" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            let Term::Literal(l) = &t else {
                return Err(value_err("LCASE requires a string literal"));
            };
            if l.datatype.is_some() {
                return Err(value_err("LCASE requires a string literal"));
            }
            Ok(str_lit(l.lexical.to_lowercase(), l.lang.as_deref()))
        }
        // STRSTARTS/STRENDS/CONTAINS（参数序：SPARQL str 在前）
        "STRSTARTS" => {
            let a = str_arg_ev(args, 0, f, row, ctx)?;
            let b = str_arg_ev(args, 1, f, row, ctx)?;
            Ok(bool_term(a.starts_with(&b)))
        }
        "STRENDS" => {
            let a = str_arg_ev(args, 0, f, row, ctx)?;
            let b = str_arg_ev(args, 1, f, row, ctx)?;
            Ok(bool_term(a.ends_with(&b)))
        }
        "CONTAINS" => {
            let a = str_arg_ev(args, 0, f, row, ctx)?;
            let b = str_arg_ev(args, 1, f, row, ctx)?;
            Ok(bool_term(a.contains(&b)))
        }
        // STRBEFORE/STRAFTER（strbefore02/strafter02 锚）：needle 须 simple literal
        //（lang needle → 错误 unbound）；命中 → lang 随第一参数保留；未命中 → 空 plain
        "STRBEFORE" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            let b = eval_arg(args, 1, f, row, ctx)?;
            let Term::Literal(a) = &t else {
                return Err(value_err("STRBEFORE requires a string literal"));
            };
            if a.datatype.is_some() {
                return Err(value_err("STRBEFORE requires a string literal"));
            }
            let Term::Literal(needle) = &b else {
                return Err(value_err("STRBEFORE requires a string literal needle"));
            };
            if needle.datatype.is_some() {
                return Err(value_err("STRBEFORE requires a string literal needle"));
            }
            if let Some(nl) = &needle.lang {
                // lang needle 须与 arg1 lang 一致（大小写无关，strbefore02 / lang-case 锚）
                if !a
                    .lang
                    .as_deref()
                    .is_some_and(|al| al.eq_ignore_ascii_case(nl))
                {
                    return Err(value_err("STRBEFORE needle language mismatch"));
                }
            }
            let (out, lang) = match a.lexical.find(&needle.lexical) {
                Some(p) => (a.lexical[..p].to_string(), a.lang.clone()),
                None => (String::new(), None),
            };
            Ok(str_lit(out, lang.as_deref()))
        }
        "STRAFTER" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            let b = eval_arg(args, 1, f, row, ctx)?;
            let Term::Literal(a) = &t else {
                return Err(value_err("STRAFTER requires a string literal"));
            };
            if a.datatype.is_some() {
                return Err(value_err("STRAFTER requires a string literal"));
            }
            let Term::Literal(needle) = &b else {
                return Err(value_err("STRAFTER requires a string literal needle"));
            };
            if needle.datatype.is_some() {
                return Err(value_err("STRAFTER requires a string literal needle"));
            }
            if let Some(nl) = &needle.lang {
                if !a
                    .lang
                    .as_deref()
                    .is_some_and(|al| al.eq_ignore_ascii_case(nl))
                {
                    return Err(value_err("STRAFTER needle language mismatch"));
                }
            }
            let (out, lang) = match a.lexical.find(&needle.lexical) {
                Some(p) => (
                    a.lexical[p + needle.lexical.len()..].to_string(),
                    a.lang.clone(),
                ),
                None => (String::new(), None),
            };
            Ok(str_lit(out, lang.as_deref()))
        }
        // ENCODE_FOR_URI：UTF-8 百分号编码（unreserved A-Za-z0-9-_.~ 不编码）
        // 批 K T3（Debt #58② 微优化）：逐字节 `format!`（每保留字节一次临时
        // String 堆分配）→ `write!` 直写复用缓冲 + `with_capacity(len)` 预分配。
        // 实证（encode_probe 临时探针 release 实测后删，~120KB 输入 ×200 迭代）：
        // 混合多字节 6.4x、全保留字符 6.3x、全 unreserved 1.0x 持平（无 format!
        // 调用面本就不分配）；正确性锁 spq_k_functions_edge::spq_k_encode_for_uri
        // _long_input（长输入解码往返恒等）+ spq_j_functions 小段锚优化前后双绿
        "ENCODE_FOR_URI" => {
            let s = str_arg_ev(args, 0, f, row, ctx)?;
            let mut out = String::with_capacity(s.len());
            for byte in s.as_bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                    out.push(*byte as char);
                } else {
                    let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
                }
            }
            Ok(str_lit(out, None))
        }
        // CONCAT：变长拼接（concat02 锚：全参同 lang → 保留；含 plain 或 lang
        // 不一致 → plain；typed 数值/IRI 参数 → 错误——data2.ttl 的 :s7 7 组合 unbound）
        "CONCAT" => {
            // 批 P（v2-H）：(lang, dir) 成对一致性——全参同 lang 且同 dir（含全有 dir）
            // → 保留两者；任一混合（含 dir 有无不一/相异）→ plain（concat.srj 逐行锚：
            // r1 全同保留 / r2 ltr+rtl / r3 ltr+无dir / r6 r7 含 plain → 全回落）
            let mut first: Option<(String, Option<rena_rdf::term::BaseDir>)> = None;
            let mut consistent = true;
            let mut out = String::new();
            for a in args {
                let t = eval_expr(a, row, ctx)?;
                let Term::Literal(l) = &t else {
                    return Err(value_err("CONCAT requires string literals"));
                };
                if l.datatype.is_some() {
                    return Err(value_err("CONCAT requires string literals"));
                }
                match (&l.lang, l.dir) {
                    (Some(lg), d) => match &first {
                        None => first = Some((lg.clone(), d)),
                        Some((el, ed)) if !el.eq_ignore_ascii_case(lg) || *ed != d => {
                            consistent = false
                        }
                        _ => {}
                    },
                    (None, _) => consistent = false,
                }
                out.push_str(&l.lexical);
            }
            match if consistent { first } else { None } {
                Some((lang, dir)) => Ok(str_lit_dir(out, Some(&lang), dir)),
                None => Ok(str_lit(out, None)),
            }
        }
        // LANGMATCHES(tag, range)：RFC 4647 basic language range（大小写不敏感，
        // '*' 通配；'en' 前缀匹配 'en-US'）
        "LANGMATCHES" => {
            let tag = str_arg_ev(args, 0, f, row, ctx)?;
            let range = str_arg_ev(args, 1, f, row, ctx)?;
            Ok(bool_term(lang_matches(&tag, &range)))
        }
        // REGEX(str, pattern [, flags])：Rust regex 近似 XPath 正则（ADR-J2）；
        // flags 子集 'i'/'s'/'m'/'x'（内联 (?imsx)），其余 flag → 错误
        "REGEX" => {
            let s = str_arg_ev(args, 0, f, row, ctx)?;
            let pat = str_arg_ev(args, 1, f, row, ctx)?;
            let flags = flags_arg(args, f, row, ctx)?;
            let re = build_regex(&pat, &flags)?;
            Ok(bool_term(re.is_match(&s)))
        }
        // REPLACE(str, pattern, replacement [, flags])：全量替换非重叠匹配；
        // 捕获组 $1/$2（Rust regex 与 XPath 同形态）
        "REPLACE" => {
            let t0 = eval_arg(args, 0, f, row, ctx)?;
            let s = str_arg(&t0)?.to_string();
            let pat = str_arg_ev(args, 1, f, row, ctx)?;
            let repl = str_arg_ev(args, 2, f, row, ctx)?;
            let flags = flags_arg(args, f, row, ctx)?;
            let re = build_regex(&pat, &flags)?;
            Ok(str_lit(
                re.replace_all(&s, &repl).into_owned(),
                lang_of(&t0).as_deref(),
            ))
        }

        // ================= 数值族（5） =================
        // ABS/CEIL/FLOOR/ROUND：家族随输入（integer→integer，decimal→decimal，
        // double→double）；ROUND 为 XPath fn:round（.5 半数向正无穷）。
        // 批 J T1 评审修复（B-M-6）：integer 家族输入走精确路径（批 M 起 i128）——
        // f64 对 |v|>2^53 丢精度（ABS(9007199254740993) → 9007199254740992 红），
        // ABS 用 checked_abs（i64::MIN 溢出 → 值类型错误，F&O FOAR0002 对齐）；
        // CEIL/FLOOR/ROUND 对整数恒等（i64 直出）
        // ================= 数值族（5，批 Q2 塔化：Big/Dec 精确层） =================
        // ABS/CEIL/FLOOR/ROUND：整数族 i128 checked/BigInt 精确直出；
        // decimal 族定点精确（函数结果口径 = fmt_num 形态：整数值不带小数点）；
        // double/float 族 f64 通道保持。批 M 注释面（f64 丢精度红）由塔根治。
        "ABS" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            match probe_num(&t) {
                NumProbe::Num(n) => match &n.value {
                    // 批 Q2（ADR-Q2-2 无界塔）：i128::MIN 溢出 → BigInt 晋升，
                    // 不再有 ABS 溢出错误面（旧 F&O FOAR0002 值错误行为退役）
                    NumValue::Int(i) => match i.checked_abs() {
                        Some(v) => Ok(int_literal_i128(v)),
                        None => Ok(integer_term(BigInt::from(*i).abs())),
                    },
                    NumValue::Big(b) => Ok(integer_term(b.abs())),
                    NumValue::Dec(d) => Ok(dec_term_fn(&d.abs_dec())),
                    NumValue::Float(v) => Ok(num_term_fn(v.abs(), n.family)),
                },
                _ => Err(value_err("expected a numeric literal")),
            }
        }
        "CEIL" | "FLOOR" | "ROUND" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            match probe_num(&t) {
                NumProbe::Num(n) => match &n.value {
                    // 整数族恒等（i128/Big 词法直出）
                    NumValue::Int(i) => Ok(int_literal_i128(*i)),
                    NumValue::Big(b) => Ok(integer_term(b.clone())),
                    NumValue::Dec(d) => {
                        let r = match f {
                            "CEIL" => d.ceil(),
                            "FLOOR" => d.floor(),
                            _ => d.round(),
                        };
                        Ok(dec_term_fn(&r))
                    }
                    NumValue::Float(v) => {
                        let g = match f {
                            "CEIL" => f64::ceil,
                            "FLOOR" => f64::floor,
                            _ => round_xpath,
                        };
                        Ok(num_term_fn(g(*v), n.family))
                    }
                },
                _ => Err(value_err("expected a numeric literal")),
            }
        }
        // RAND：xsd:double ∈ [0,1)（ADR-J6 非确定族，豁免保留至实测转绿）
        "RAND" => Ok(num_term_fn(rand_unit(), NumFamily::Dbl)),

        // ================= 日期族（9，datetime.rs ADR-J3） =================
        // NOW：读 ExecCtx 构造期缓存（B-M-2：§17.4.5.1 同一查询执行内同值——
        // 每次求值调 now_utc() 会在跨行多次求值时产出不同值，违规）
        "NOW" => Ok(Term::Literal(Literal {
            lexical: ctx.now_lexical.clone(),
            datatype: Some(NamedNode::new(XSD_DATETIME)),
            lang: None,

            dir: None,
        })),
        // YEAR/MONTH/DAY/HOURS/MINUTES：词法本地分量 → xsd:integer
        "YEAR" | "MONTH" | "DAY" | "HOURS" | "MINUTES" => {
            let dt = date_arg(&eval_arg(args, 0, f, row, ctx)?)?;
            let v = match f {
                "YEAR" => dt.year as i64,
                "MONTH" => dt.month as i64,
                "DAY" => dt.day as i64,
                "HOURS" => dt.hour as i64,
                _ => dt.minute as i64,
            };
            Ok(int_literal(v))
        }
        // SECONDS：含小数秒 → xsd:decimal（积分量词法不带小数点，seconds-01 锚）
        "SECONDS" => {
            let dt = date_arg(&eval_arg(args, 0, f, row, ctx)?)?;
            let s = dt.second;
            let lexical = if s.fract() == 0.0 {
                (s as i64).to_string()
            } else {
                fmt_decimal(s)
            };
            Ok(Term::Literal(Literal {
                lexical,
                datatype: Some(NamedNode::new(XSD_DECIMAL)),
                lang: None,

                dir: None,
            }))
        }
        // TZ：时区词法原样（"Z"/"+05:30"/"-08:00"）；无时区 → 空串
        "TZ" => {
            let dt = date_arg(&eval_arg(args, 0, f, row, ctx)?)?;
            let lex = dt.tz.map(|tz| tz.lexical).unwrap_or_default();
            Ok(str_lit(lex, None))
        }
        // TIMEZONE：偏移 → xsd:dayTimeDuration（Z/+00:00 → PT0S；无时区 → 错误）
        "TIMEZONE" => {
            let dt = date_arg(&eval_arg(args, 0, f, row, ctx)?)?;
            let tz = dt
                .tz
                .ok_or_else(|| value_err("TIMEZONE requires a timezone"))?;
            Ok(Term::Literal(Literal {
                lexical: duration_from_offset(tz.offset_minutes),
                datatype: Some(NamedNode::new(XSD_DAYTIME_DURATION)),
                lang: None,

                dir: None,
            }))
        }

        // ================= 哈希族（5，自实现 crypto.rs） =================
        "MD5" | "SHA1" | "SHA256" | "SHA384" | "SHA512" => {
            let s = str_arg_ev(args, 0, f, row, ctx)?;
            let h = match f {
                "MD5" => crate::crypto::md5_hex(s.as_bytes()),
                "SHA1" => crate::crypto::sha1_hex(s.as_bytes()),
                "SHA256" => crate::crypto::sha256_hex(s.as_bytes()),
                "SHA384" => crate::crypto::sha384_hex(s.as_bytes()),
                _ => crate::crypto::sha512_hex(s.as_bytes()),
            };
            Ok(str_lit(h, None))
        }

        // ================= term/判定族（9；isURI = isIRI 别名） =================
        "ISIRI" | "ISURI" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            Ok(bool_term(matches!(t, Term::NamedNode(_))))
        }
        "ISBLANK" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            Ok(bool_term(matches!(t, Term::BlankNode(_))))
        }
        "ISLITERAL" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            Ok(bool_term(matches!(t, Term::Literal(_))))
        }
        // isNumeric：严格按 typed 数值（integer/decimal/double/float）判定——
        // plain string 非数值（#48 用户验收轮症状：isBlank 投影列消失同族修复）
        "ISNUMERIC" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            Ok(bool_term(is_numeric(&t)))
        }
        // LANG：lang 标签（无 lang → 空串；canonical 模型 lang 即基语言——
        // `@en--ltr` 经摄入归一后为 "en"，lang-basedir#lang 锚）
        "LANG" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            let Term::Literal(l) = &t else {
                return Err(value_err("LANG requires a literal"));
            };
            Ok(str_lit(l.lang.clone().unwrap_or_default(), None))
        }
        // 批 P（v2-H）LANGDIR：dir 标签（"ltr"/"rtl"；无 dir → 空串；非字面量 →
        // 值类型错误——langdir.srj x5 IRI unbound 锚）
        "LANGDIR" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            let Term::Literal(l) = &t else {
                return Err(value_err("LANGDIR requires a literal"));
            };
            Ok(str_lit(
                l.dir.map(|d| d.as_str()).unwrap_or_default().to_string(),
                None,
            ))
        }
        // 批 P（v2-H）hasLANG：字面量且有 lang（含 dir 形态）→ true；其余 → false
        //（haslang.srj 锚：typed 字面量/IRI 均 false 不报错）
        "HASLANG" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            Ok(bool_term(matches!(
                &t,
                Term::Literal(l) if l.lang.is_some()
            )))
        }
        // 批 P（v2-H）hasLANGDIR：字面量且有 dir → true；其余 → false（haslangdir.srj 锚）
        "HASLANGDIR" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            Ok(bool_term(matches!(&t, Term::Literal(l) if l.dir.is_some())))
        }
        // STRDT(str, dtIRI)：simple literal + datatype IRI（xsd:string → plain，RDF 1.1）
        "STRDT" => {
            let s = eval_arg(args, 0, f, row, ctx)?;
            let d = eval_arg(args, 1, f, row, ctx)?;
            let Term::Literal(l) = &s else {
                return Err(value_err("STRDT requires a simple literal"));
            };
            if l.lang.is_some() || l.datatype.is_some() {
                return Err(value_err("STRDT requires a simple literal"));
            }
            let Term::NamedNode(dt) = &d else {
                return Err(value_err("STRDT requires a datatype IRI"));
            };
            Ok(Term::Literal(Literal {
                lexical: l.lexical.clone(),
                datatype: normalize_datatype(Some(dt.clone())),
                lang: None,

                dir: None,
            }))
        }
        // STRLANG(str, lang)：simple literal + lang 标签。
        // 批 J T1 评审修复（B-M-5）：第二参必须 simple literal（datatype 与 lang
        // 均为 None）——'42'^^xsd:integer / 'en'@fr 作为标签 → 值类型错误
        "STRLANG" => {
            let s = eval_arg(args, 0, f, row, ctx)?;
            let l2 = eval_arg(args, 1, f, row, ctx)?;
            let Term::Literal(l) = &s else {
                return Err(value_err("STRLANG requires a simple literal"));
            };
            if l.lang.is_some() || l.datatype.is_some() {
                return Err(value_err("STRLANG requires a simple literal"));
            }
            let Term::Literal(lang) = &l2 else {
                return Err(value_err("STRLANG requires a language tag string"));
            };
            if lang.datatype.is_some() || lang.lang.is_some() {
                return Err(value_err("STRLANG requires a simple literal language tag"));
            }
            // 批 P（v2-H）：空 lang 标签 → 值类型错误（strlang.srj term2 unbound 锚）
            if lang.lexical.is_empty() {
                return Err(value_err("STRLANG requires a non-empty language tag"));
            }
            Ok(Term::Literal(Literal {
                lexical: l.lexical.clone(),
                datatype: None,
                lang: Some(lang.lexical.clone()),

                dir: None,
            }))
        }
        // 批 P（v2-H）STRLANGDIR(str, lang, dir)：构造 dir 字面量（strlangdir.srj
        // 真值表锚：大写 "LTR"/空 dir/空 lang/非 simple literal 首参/非字面量参数
        // 全 error→unbound；`--` 后缀值经 split_lang_dir 校验——"ltr"/"rtl" 小写唯一）
        "STRLANGDIR" => {
            let s = eval_arg(args, 0, f, row, ctx)?;
            let l2 = eval_arg(args, 1, f, row, ctx)?;
            let d3 = eval_arg(args, 2, f, row, ctx)?;
            let Term::Literal(l) = &s else {
                return Err(value_err("STRLANGDIR requires a simple literal"));
            };
            if l.lang.is_some() || l.datatype.is_some() {
                return Err(value_err("STRLANGDIR requires a simple literal"));
            }
            let Term::Literal(lang) = &l2 else {
                return Err(value_err("STRLANGDIR requires a language tag string"));
            };
            if lang.datatype.is_some() || lang.lang.is_some() || lang.lexical.is_empty() {
                return Err(value_err(
                    "STRLANGDIR requires a non-empty simple language tag",
                ));
            }
            let Term::Literal(dir_lit) = &d3 else {
                return Err(value_err("STRLANGDIR requires a base direction string"));
            };
            if dir_lit.datatype.is_some() || dir_lit.lang.is_some() {
                return Err(value_err("STRLANGDIR requires a simple direction string"));
            }
            let (_, dir) = rena_rdf::term::split_lang_dir(&format!("x--{}", dir_lit.lexical))
                .map_err(|_| value_err("STRLANGDIR direction must be ltr|rtl (lowercase)"))?;
            Ok(Term::Literal(Literal {
                lexical: l.lexical.clone(),
                datatype: None,
                lang: Some(lang.lexical.clone()),
                dir,
            }))
        }
        // 批 Q1（v2-J）：TRIPLE(s, p, o) 构造（SPARQL 1.2 §17.4——parser 函数名
        // 归一大写形态）；p 须 IRI，s 须 IRI/bnode，o 任意项（可嵌套）。
        // 批 Q1b T3 收严（triple-on-triple-terms 锚）：s/p 位 triple → 值类型
        // 错误（unbound）——Q1 曾放 s 位 triple，套件实证构造函数不收（数据
        // 文法 ttSubject 嵌套与构造函数域不同面）
        "TRIPLE" => {
            let s_t = eval_arg(args, 0, f, row, ctx)?;
            let p_t = eval_arg(args, 1, f, row, ctx)?;
            let o_t = eval_arg(args, 2, f, row, ctx)?;
            let p = match &p_t {
                Term::NamedNode(n) => n.clone(),
                _ => return Err(value_err("TRIPLE predicate must be an IRI")),
            };
            match &s_t {
                Term::NamedNode(_) | Term::BlankNode(_) => {}
                _ => return Err(value_err("TRIPLE subject must be IRI or bnode")),
            }
            Ok(Term::Triple(std::sync::Arc::new(
                rena_rdf::triple_term::TripleTerm::new(s_t, p, o_t),
            )))
        }
        // 批 Q1：isTriple 判定（非 triple → false 不报错；expression#triple-on-* 锚）
        "ISTRIPLE" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            Ok(bool_term(matches!(t, Term::Triple(_))))
        }
        // 批 Q1：SUBJECT/PREDICATE/OBJECT 取件（非 triple → 值类型错误→unbound）
        "SUBJECT" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            match t {
                Term::Triple(tt) => Ok(tt.s().clone()),
                _ => Err(value_err("SUBJECT requires a triple term")),
            }
        }
        "PREDICATE" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            match t {
                Term::Triple(tt) => Ok(Term::NamedNode(NamedNode::new(tt.p.0.as_str()))),
                _ => Err(value_err("PREDICATE requires a triple term")),
            }
        }
        "OBJECT" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            match t {
                Term::Triple(tt) => Ok(tt.o().clone()),
                _ => Err(value_err("OBJECT requires a triple term")),
            }
        }
        // SAMETERM(a, b)：值/类型敏感相等
        "SAMETERM" => {
            let a = eval_arg(args, 0, f, row, ctx)?;
            let b = eval_arg(args, 1, f, row, ctx)?;
            Ok(bool_term(term_same_term(&a, &b)))
        }
        // IRI/URI：string → IRI（无 base 环境，仅绝对 IRI）；IRI → 原样
        "IRI" | "URI" => {
            let t = eval_arg(args, 0, f, row, ctx)?;
            match t {
                Term::NamedNode(_) => Ok(t),
                Term::Literal(l) if l.datatype.is_none() && l.lang.is_none() => {
                    if l.lexical.contains(':') {
                        Ok(Term::NamedNode(NamedNode::new(l.lexical)))
                    } else {
                        Err(value_err("IRI resolution requires an absolute IRI"))
                    }
                }
                _ => Err(value_err("IRI/URI requires a string or IRI")),
            }
        }

        // ================= 杂项（IF 惰性 + BNODE/UUID/STRUUID 非确定族） =================
        // IF(cond, a, b)：惰性二选一——未选分支不求值（IF(true,1,1/0) 不报错）；
        // 条件值类型错误 → 整体错误（不绑定）。条件 EBV 走 §17.2.2 全规则
        // （B-M-4：IF(0,1,2)=2——0 为 false；IF('0'^^xsd:boolean,1,2)=2）
        "IF" => {
            if args.len() < 3 {
                return Err(value_err("IF requires 3 arguments"));
            }
            let cond = eval_expr(&args[0], row, ctx)?;
            if ebv(&cond)? {
                eval_expr(&args[1], row, ctx)
            } else {
                eval_expr(&args[2], row, ctx)
            }
        }
        // UUID()：urn:uuid: IRI（8-4-4-4-12 形态，uuid01/02 同型断言）
        "UUID" => Ok(Term::NamedNode(NamedNode::new(format!(
            "urn:uuid:{}",
            uuid_v4()
        )))),
        // STRUUID()：plain literal 36 字符（struuid01 同型断言）
        "STRUUID" => Ok(str_lit(uuid_v4(), None)),
        // BNODE() 无参随机标签；BNODE(str) 同串同标签（查询内确定性）
        "BNODE" => {
            if let Some(a) = args.first() {
                let t = eval_expr(a, row, ctx)?;
                let Term::Literal(l) = &t else {
                    return Err(value_err("BNODE requires a string literal"));
                };
                let h = crate::crypto::md5_hex(l.lexical.as_bytes());
                Ok(Term::BlankNode(format!("b{h}")))
            } else {
                Ok(Term::BlankNode(format!("b{:016x}", rand_u64())))
            }
        }

        // 批 R T6-A3（ADR-R10）：宿主自定义函数钩（SHACL 1.2
        // ListParameterExpressionFunction 等）。实参严格求值——未绑/值错误经
        // eval_expr 既有通道传播（BIND 不绑定/FILTER false）；Ok(None) 空结果
        // 同值错误回落
        _ => {
            if let Some(resolver) = ctx.custom_fn {
                if resolver.knows(f) {
                    let mut argv: Vec<Term> = Vec::with_capacity(args.len());
                    for a in args {
                        argv.push(eval_expr(a, row, ctx)?);
                    }
                    return match resolver.call(ctx.graph, f, &argv)? {
                        Some(t) => Ok(t),
                        None => Err(ExprError::Value(format!(
                            "自定义函数空结果（调用位 unbound）: {f}"
                        ))),
                    };
                }
            }
            // 未知函数 = 查询级静态性错误（SPARQL §17.4；v1 catch-all 静默 None 消除）
            Err(ExprError::UnknownFunction(f.to_string()))
        }
    }
}

/// 自定义函数解析钩（批 R T6-A3，ADR-R10）：SHACL 1.2 sh:ListParameterExpressionFunction
/// 等宿主自定义函数的调用位。`knows`=false 的 IRI 维持 UnknownFunction 静态拒绝
/// （预检/运行时分发表双入口同查，名单一致性不变式与 is_known_builtin 同则）。
pub trait CustomFnResolver {
    /// 静态预检放行判定（须与 call 可解析集一致）
    fn knows(&self, iri: &str) -> bool;
    /// 调用求值：`graph` = 数据默认图读视图；`args` = 已求值实参（未绑实参
    /// 在 eval_expr 层已按值错误回落，不达本界）。Ok(Some)=单值；Ok(None)=
    /// 空结果（调用位按值错误回落——BIND 不绑定/FILTER false）；Err 按
    /// ExprError 两分层传播。
    fn call(&self, graph: &dyn Graph, iri: &str, args: &[Term]) -> Result<Option<Term>, ExprError>;
}

/// 内置函数名集合判定（预检与分发表双入口单源；批 J T1 评审修复 B-M-2）。
/// 名单须与 `eval_function` 的 match 臂一一对应——多则预检放行运行时报
/// UnknownFunction（一致），少则合法函数被预检误拒（不一致，禁止）。
/// v2 扩展函数注册钩子：新扩展函数在此追加名单，预检即放行（B-M-2 注记）。
pub(crate) fn is_known_builtin(iri: &str) -> bool {
    match iri {
        // 既有 5（IN/NOT_IN parser 脱糖；DATATYPE/COALESCE/STR/BOUND）
        "IN" | "NOT_IN" | "DATATYPE" | "COALESCE" | "STR" | "BOUND"
        // cast 6（xsd: 前缀展开为完整 IRI；dateTime 不占 cast 名额，ADR-J3）
        | XSD_INTEGER | XSD_STRING | XSD_BOOLEAN | XSD_DECIMAL | XSD_DOUBLE | XSD_FLOAT
        // 字符串族（15）
        | "STRLEN" | "SUBSTR" | "UCASE" | "LCASE" | "STRSTARTS" | "STRENDS"
        | "CONTAINS" | "STRBEFORE" | "STRAFTER" | "ENCODE_FOR_URI" | "CONCAT"
        | "LANGMATCHES" | "REGEX" | "REPLACE"
        // 数值族（5）
        | "ABS" | "CEIL" | "FLOOR" | "ROUND" | "RAND"
        // 日期族（9）
        | "NOW" | "YEAR" | "MONTH" | "DAY" | "HOURS" | "MINUTES" | "SECONDS"
        | "TZ" | "TIMEZONE"
        // 哈希族（5）
        | "MD5" | "SHA1" | "SHA256" | "SHA384" | "SHA512"
        // term/判定族（9）
        | "ISIRI" | "ISURI" | "ISBLANK" | "ISLITERAL" | "ISNUMERIC" | "LANG"
        | "STRDT" | "STRLANG" | "SAMETERM" | "IRI" | "URI"
        // 批 P（v2-H）：dir 语言标签族四件（SPARQL 1.2 §17.4 扩展）
        | "LANGDIR" | "HASLANG" | "HASLANGDIR" | "STRLANGDIR"
        // 批 Q1（v2-J）：triple term 函数族五件
        | "TRIPLE" | "ISTRIPLE" | "SUBJECT" | "PREDICATE" | "OBJECT"
        // 杂项（IF/UUID/STRUUID/BNODE）
        | "IF" | "UUID" | "STRUUID" | "BNODE" => true,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// shnex-sparql 委托求值（批 R T4 / ADR-R3）
// ---------------------------------------------------------------------------

/// SHACL 1.2 node expression 的 `sparql:FN` 求值入口（rena-shacl 红线：rena-shacl
/// lib 不依赖本 crate——`SparqlEvaluator::eval_fn` 双桥〔tests/common + rena-fuseki〕
/// 委托至此单源实现）。
///
/// - `local` = sparql: 命名空间本地名（`"abs"`/`"logical-and"`/`"sameValue"`…）；
/// - `args` = 已求值参数项，`None` = unbound（参数表达式空结果语义）；
/// - 返回：`Ok(Some)`=单值；`Ok(None)`=SPARQL 值类型/求值错误（shnex 空结果语义）；
///   `Err(UnknownFunction)`=未映射本地名（fail-closed）。
///
/// 参数承载为 `Expr::Term` 常量项（bnode/triple term 不经查询文本序列化——
/// isBlank(bnode()) 形态实证面，ADR-R3 修订①）。71 函数零图依赖（纯函数），
/// `graph` 仅供 ExecCtx 构造（未来图感知函数扩展面）。
pub fn eval_shnex_sparql_fn<G: Graph>(
    graph: &G,
    local: &str,
    args: Vec<Option<Term>>,
) -> Result<Option<Term>, ExprError> {
    use crate::algebra::Expr as E;
    // unbound 承载族（bound/coalesce 语义须见 unbound——不经「None→空结果」短路）
    match local {
        "bound" => return Ok(Some(bool_term(args.first().is_some_and(Option::is_some)))),
        "coalesce" => return Ok(args.into_iter().flatten().next()),
        _ => {}
    }
    let mut eargs: Vec<Expr> = Vec::with_capacity(args.len());
    for a in args {
        match a {
            Some(t) => eargs.push(E::Term(t)),
            // 任一参数 unbound → SPARQL 求值错误（§17.4 函数无 unbound 参数语义）
            // → shnex 空结果
            None => return Ok(None),
        }
    }
    let arity = |n: usize| -> Result<(), ExprError> {
        if eargs.len() != n {
            return Err(ExprError::Value(format!(
                "sparql:{local} 参数数须为 {n}，实 {}",
                eargs.len()
            )));
        }
        Ok(())
    };
    let b = |i: usize| Box::new(eargs[i].clone());
    let call = |name: &str| E::FunctionCall {
        iri: NamedNode::new(name),
        args: eargs.clone(),
    };
    let expr: Expr = match local {
        // ---- 运算符族（kebab-case 本地名 → Algebra 变体直译；§17.3/§17.4 映射）----
        "plus" => {
            arity(2)?;
            E::Add(b(0), b(1))
        }
        "subtract" => {
            arity(2)?;
            E::Sub(b(0), b(1))
        }
        "multiply" => {
            arity(2)?;
            E::Mul(b(0), b(1))
        }
        "divide" => {
            arity(2)?;
            E::Div(b(0), b(1))
        }
        // 一元 ±：经二元 0 加减脱糖（数值塔同通路——plus(0,x) 恒等 x 值族）
        "unary-minus" => {
            arity(1)?;
            E::Sub(Box::new(E::Term(int_literal(0))), b(0))
        }
        "unary-plus" => {
            arity(1)?;
            E::Add(Box::new(E::Term(int_literal(0))), b(0))
        }
        // sameValue = 值空间等（§sameValue 语义面；不可比较 → 求值错误 → 空结果），
        // sameTerm = RDF 项等（词法+datatype+lang 严格）——SHC-112 双锚
        "equals" | "sameValue" => {
            arity(2)?;
            E::Eq(b(0), b(1))
        }
        "not-equals" => {
            arity(2)?;
            E::Ne(b(0), b(1))
        }
        "less-than" => {
            arity(2)?;
            E::Lt(b(0), b(1))
        }
        "less-than-or-equal" => {
            arity(2)?;
            E::Le(b(0), b(1))
        }
        "greater-than" => {
            arity(2)?;
            E::Gt(b(0), b(1))
        }
        "greater-than-or-equal" => {
            arity(2)?;
            E::Ge(b(0), b(1))
        }
        "logical-and" => {
            arity(2)?;
            E::And(b(0), b(1))
        }
        "logical-or" => {
            arity(2)?;
            E::Or(b(0), b(1))
        }
        "logical-not" => {
            arity(1)?;
            E::Not(b(0))
        }
        // ---- 直名函数族（本地名 → SPARQL 内建函数名映射表，56 件）----
        "abs" => call("ABS"),
        "bnode" => call("BNODE"),
        "ceil" => call("CEIL"),
        "concat" => call("CONCAT"),
        "contains" => call("CONTAINS"),
        "datatype" => call("DATATYPE"),
        "day" => call("DAY"),
        "encode" => call("ENCODE_FOR_URI"),
        "floor" => call("FLOOR"),
        "hasLang" => call("HASLANG"),
        "hasLangdir" => call("HASLANGDIR"),
        "hours" => call("HOURS"),
        "if" => call("IF"),
        "iri" => call("IRI"),
        "isBlank" => call("ISBLANK"),
        "isIRI" => call("ISIRI"),
        "isLiteral" => call("ISLITERAL"),
        "isNumeric" => call("ISNUMERIC"),
        "isTriple" => call("ISTRIPLE"),
        "isURI" => call("ISURI"),
        "lang" => call("LANG"),
        "langMatches" => call("LANGMATCHES"),
        "langdir" => call("LANGDIR"),
        "lcase" => call("LCASE"),
        "md5" => call("MD5"),
        "minutes" => call("MINUTES"),
        "month" => call("MONTH"),
        "object" => call("OBJECT"),
        "predicate" => call("PREDICATE"),
        "regex" => call("REGEX"),
        "replace" => call("REPLACE"),
        "round" => call("ROUND"),
        "sameTerm" => call("SAMETERM"),
        "seconds" => call("SECONDS"),
        "sha1" => call("SHA1"),
        "sha256" => call("SHA256"),
        "sha384" => call("SHA384"),
        "sha512" => call("SHA512"),
        "str" => call("STR"),
        "strafter" => call("STRAFTER"),
        "strbefore" => call("STRBEFORE"),
        "strdt" => call("STRDT"),
        "strends" => call("STRENDS"),
        "strlang" => call("STRLANG"),
        "strlangdir" => call("STRLANGDIR"),
        "strlen" => call("STRLEN"),
        "strstarts" => call("STRSTARTS"),
        "struuid" => call("STRUUID"),
        "subject" => call("SUBJECT"),
        "substr" => call("SUBSTR"),
        "timezone" => call("TIMEZONE"),
        "triple" => call("TRIPLE"),
        "tz" => call("TZ"),
        "ucase" => call("UCASE"),
        "uri" => call("URI"),
        "uuid" => call("UUID"),
        "year" => call("YEAR"),
        other => return Err(ExprError::UnknownFunction(format!("sparql:{other}"))),
    };
    // shnex 比对口径：Jena 词法对齐挂委托边界（srt:/SPARQL 套件不经此——eval_srl_fn）
    match eval_const_expr(graph, &expr)? {
        Some(t) => Ok(Some(shacl_harness_decimal_lexical(local, t))),
        None => Ok(None),
    }
}

/// 常量项表达式求值（ExecCtx 默认装配单源——eval_shnex_sparql_fn 与 eval_srl_fn
/// 共用；镜像 execute_algebra_full 同口径护栏：EXISTS 预算/墙钟）。
/// 静态性错误（UnknownFunction/ResourceLimit）穿透；值类型错误 → Ok(None)。
fn eval_const_expr<G: Graph>(graph: &G, expr: &Expr) -> Result<Option<Term>, ExprError> {
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    let rows_seen_cell = std::cell::Cell::new(0u64);
    let ctx = ExecCtx {
        graph,
        named_graphs: &[],
        service_executor: None,
        union_default: false,
        now_lexical: DateTime::now_utc().to_lexical(),
        active_graph: GraphName::Default,
        active_default_graph: None,
        from_default: Vec::new(),
        from_named: Vec::new(),
        exists_evals: &exists_evals,
        max_exists_evals: MAX_EXISTS_EVALS,
        rows_seen: &rows_seen_cell,
        exec_deadline: WallInstant::now() + MAX_EXEC_WALLCLOCK,
        union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
        knn_ann_cache: std::rc::Rc::default(),
        custom_fn: None,
        // 批 AK（ADR-AK3）：常量项求值面无 HNSW 注入（knn_ann 非表达式通路）
        embedding_index: None,
        // 批 AQ（ADR-AQ3）：常量项求值面无 score 注入（rena:score 非表达式通路）
        score_registry: None,
        // 批 BB（ADR-BB3）：统计槽默认 None（测试构造点机械补行——批 AQ 先例）
        score_stats: None,
    };
    match eval_expr(expr, &Bindings::new(), &ctx) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// SRL 表达式函数求值（批 S2 T1 / ADR-S2-2）
// ---------------------------------------------------------------------------

/// SRL（SHACL 1.2 Rules / Shape Rules Language）表达式函数求值入口——rena-owl
/// SRL 求值器 `SrlFnEvaluator` trait 注入桥（owl tests + rena-fuseki）委托至此
/// 单源实现（rena-owl 红线：lib 仅依 rena-rdf/rena-storage，ADR-S1/S2）。
///
/// `name` 三臂分派：
/// ① 运算符本地名（"plus"/"subtract"/"multiply"/"divide"/"unary-minus"/"unary-plus"/
///   "equals"/"not-equals"/"less-than"/"less-than-or-equal"/"greater-than"/
///   "greater-than-or-equal"/"logical-and"/"logical-or"/"logical-not"）——与 shnex
///   74 本地名表同名单源（harness 词法臂对运算符族恒 no-op，直复用）；
/// ② SPARQL 内建大写名（"STR"/"ABS"/"TRIPLE"…`is_known_builtin` 全表）与 xsd cast
///   完整 IRI（cast 6 占名同表）→ 直接构造函数调用项求值；
/// ③ 其余 → `Err(UnknownFunction)`（fail-closed）。
///
/// 排除臂（fail-closed 防语义错装）："IF"/"NOW"——SRL 控制形式（惰性分支 / 规则集
/// 求值期钉值）由 rena-owl 求值器原生承担，不经函数调度。
/// 词法口径：**不挂** `shacl_harness_decimal_lexical`（Jena 词法对齐为 shnex
/// node-expr 套件专属；srt: 套件为项等比对，SPARQL 原生词法面不动）。
/// `args` 元素 None = 求值错误/unbound 承载 → `Ok(None)`（SRL 解剔除语义位）。
pub fn eval_srl_fn<G: Graph>(
    graph: &G,
    name: &str,
    args: Vec<Option<Term>>,
) -> Result<Option<Term>, ExprError> {
    use crate::algebra::Expr as E;
    // 运算符本地名族（批 R 74 表子集——SRL 运算符调度名与 shnex 同名同义）
    const OP_LOCALS: [&str; 15] = [
        "plus",
        "subtract",
        "multiply",
        "divide",
        "unary-minus",
        "unary-plus",
        "equals",
        "not-equals",
        "less-than",
        "less-than-or-equal",
        "greater-than",
        "greater-than-or-equal",
        "logical-and",
        "logical-or",
        "logical-not",
    ];
    if OP_LOCALS.contains(&name) {
        return eval_shnex_sparql_fn(graph, name, args);
    }
    if matches!(name, "IF" | "NOW") {
        return Err(ExprError::UnknownFunction(format!(
            "SRL 控制形式 {name} 由规则求值器原生承担（惰性分支/求值期钉值），不经函数调度"
        )));
    }
    if !is_known_builtin(name) {
        return Err(ExprError::UnknownFunction(format!(
            "SRL 未知函数/未支持自由函数: {name}"
        )));
    }
    let mut eargs: Vec<Expr> = Vec::with_capacity(args.len());
    for a in args {
        match a {
            Some(t) => eargs.push(E::Term(t)),
            // 任一参数求值错误 → SPARQL 求值错误 → SRL 解剔除位（Ok(None)）
            None => return Ok(None),
        }
    }
    let expr = E::FunctionCall {
        iri: NamedNode::new(name),
        args: eargs,
    };
    eval_const_expr(graph, &expr)
}

/// SHACL 1.2 套件 harness 词法惯例对齐（批 R T4 实测裁决）：node-expr 期望面为
/// **项等**比对（node-expr/README「output nodes are equal」），期望文件记录 Jena
/// 词法——ceil/floor/round 整值 decimal 带一位小数（"4.0" 非 "4"；XPath F&O
/// fn:ceiling(10.5)=11.0 示例同口径）；seconds 整值分量两位零填（"00"）。
/// SPARQL 套件为数值**值比较**（norm_literal_parts f64 规范化面），本对齐只挂
/// 委托边界——SPARQL 函数既有词法面不扰（批 J seconds-01「不带小数点」锚维持）。
fn shacl_harness_decimal_lexical(local: &str, t: Term) -> Term {
    let Term::Literal(l) = &t else { return t };
    if l.datatype.as_ref().map(|d| d.0.as_str()) != Some(XSD_DECIMAL) {
        return t;
    }
    let mut lex = l.lexical.clone();
    match local {
        "ceil" | "floor" | "round" => {
            if !lex.contains('.') {
                lex.push_str(".0");
            }
        }
        // 整值分量一位数 → 两位零填（dateTime 词法秒段惯例）；小数秒/两位段不动
        "seconds" if lex.len() == 1 && lex.bytes().all(|b| b.is_ascii_digit()) => {
            lex = format!("0{lex}");
        }
        _ => {}
    }
    if lex == l.lexical {
        return t;
    }
    Term::Literal(Literal {
        lexical: lex,
        datatype: Some(NamedNode::new(XSD_DECIMAL)),
        lang: None,
        dir: None,
    })
}

/// 未知函数静态预检（批 J T1 评审修复 B-M-2）：执行前遍历 Algebra 表达式树
/// （含 EXISTS/NOT EXISTS 内嵌模式与聚合表达式），凡 FunctionCall IRI 不在
/// 内置集合 → 查询级静态性错误。
/// 动机：AND/OR 短路、IF/COALESCE 惰性分支会在求值期吞掉未知函数——
/// `FILTER(false && UNKNOWN(?x))` 旧行为静默通过，ADR-J1「四路一律传播」
/// 宣称不成立（Jena 编译期即报）；预检使短路路径同样报错。
/// 与运行时 eval_function catch-all 双保险：预检覆盖惰性/短路死角，
/// 运行时覆盖预检遗漏（名单漂移）——任一先触发均报 UnknownFunction。
pub(crate) fn precheck_unknown_functions(
    pat: &GraphPattern,
    custom_fn: Option<&(dyn CustomFnResolver + Send + Sync)>,
) -> Result<(), String> {
    fn walk_expr(
        e: &Expr,
        first: &mut Option<String>,
        custom_fn: Option<&(dyn CustomFnResolver + Send + Sync)>,
    ) {
        if first.is_some() {
            return;
        }
        match e {
            Expr::FunctionCall { iri, args } => {
                // 批 R T6-A3（ADR-R10）：宿主自定义函数钩放行（knows=false 仍拒）
                if !is_known_builtin(&iri.0) && !custom_fn.is_some_and(|c| c.knows(&iri.0)) {
                    *first = Some(iri.0.clone());
                    return;
                }
                for a in args {
                    walk_expr(a, first, custom_fn);
                }
            }
            Expr::Variable(_) | Expr::Term(_) => {}
            Expr::Not(a) => walk_expr(a, first, custom_fn),
            Expr::Exists(p) | Expr::NotExists(p) => walk_pattern(p, first, custom_fn),
            Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Eq(a, b)
            | Expr::Ne(a, b)
            | Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b) => {
                walk_expr(a, first, custom_fn);
                walk_expr(b, first, custom_fn);
            }
        }
    }
    fn walk_agg(
        a: &AggExpr,
        first: &mut Option<String>,
        custom_fn: Option<&(dyn CustomFnResolver + Send + Sync)>,
    ) {
        if first.is_some() {
            return;
        }
        match a {
            AggExpr::Count { expr, .. } => {
                if let Some(e) = expr {
                    walk_expr(e, first, custom_fn);
                }
            }
            AggExpr::Sum { expr, .. }
            | AggExpr::Min { expr, .. }
            | AggExpr::Max { expr, .. }
            | AggExpr::Avg { expr, .. }
            | AggExpr::GroupConcat { expr, .. }
            | AggExpr::Sample { expr, .. } => walk_expr(expr, first, custom_fn),
        }
    }
    /// 图模式遍历（批 K T1 迭代化，评审 C-2）：显式工作栈 DFS——纯遍历不构造，
    /// **先序不变式**：LIFO 按递归版访问序逆序压栈，弹出序 = 递归版 match 臂序
    /// （Filter 先 expr 后 inner；LeftJoin 先 left 后 right 后 expr；Extend 先
    /// inner 后 expr；Group 先 inner 后 aggregations 序；OrderBy 先 inner 后
    /// conditions 序）——首个未知函数的报告与递归版一致（结果 + 报错内容等价）。
    /// 表达式树经 walk_expr 保持递归（parser MAX_PARSE_DEPTH=128 封顶有界面），
    /// Expr::Exists/NotExists 跨层回本函数迭代入口。
    fn walk_pattern(
        p: &GraphPattern,
        first: &mut Option<String>,
        custom_fn: Option<&(dyn CustomFnResolver + Send + Sync)>,
    ) {
        enum Work<'a> {
            Pat(&'a GraphPattern),
            Expr(&'a Expr),
            Agg(&'a AggExpr),
        }
        let mut stack: Vec<Work> = vec![Work::Pat(p)];
        while let Some(w) = stack.pop() {
            if first.is_some() {
                return;
            }
            match w {
                Work::Expr(e) => walk_expr(e, first, custom_fn),
                Work::Agg(a) => walk_agg(a, first, custom_fn),
                Work::Pat(p) => match p {
                    GraphPattern::Bgp(_)
                    | GraphPattern::Values { .. }
                    | GraphPattern::Empty
                    | GraphPattern::Path { .. } => {}
                    GraphPattern::Filter { expr, inner } => {
                        stack.push(Work::Pat(inner));
                        stack.push(Work::Expr(expr));
                    }
                    GraphPattern::LeftJoin { left, right, expr } => {
                        if let Some(e) = expr {
                            stack.push(Work::Expr(e));
                        }
                        stack.push(Work::Pat(right));
                        stack.push(Work::Pat(left));
                    }
                    GraphPattern::Join(l, r)
                    | GraphPattern::Union(l, r)
                    | GraphPattern::Minus(l, r)
                    | GraphPattern::SemiJoin { left: l, right: r }
                    | GraphPattern::AntiJoin { left: l, right: r } => {
                        stack.push(Work::Pat(r));
                        stack.push(Work::Pat(l));
                    }
                    GraphPattern::Graph { inner, .. }
                    | GraphPattern::Subquery { algebra: inner, .. }
                    | GraphPattern::Project { inner, .. }
                    | GraphPattern::Slice { inner, .. }
                    | GraphPattern::Service { inner, .. } => stack.push(Work::Pat(inner)),
                    GraphPattern::Distinct(inner) | GraphPattern::Reduced(inner) => {
                        stack.push(Work::Pat(inner))
                    }
                    GraphPattern::Group {
                        inner,
                        aggregations,
                        ..
                    } => {
                        for (_, a) in aggregations.iter().rev() {
                            stack.push(Work::Agg(a));
                        }
                        stack.push(Work::Pat(inner));
                    }
                    GraphPattern::Extend { inner, expr, .. } => {
                        stack.push(Work::Expr(expr));
                        stack.push(Work::Pat(inner));
                    }
                    GraphPattern::OrderBy { inner, conditions } => {
                        for (e, _) in conditions.iter().rev() {
                            stack.push(Work::Expr(e));
                        }
                        stack.push(Work::Pat(inner));
                    }
                },
            }
        }
    }
    let mut first = None;
    walk_pattern(pat, &mut first, custom_fn);
    first.map(Err).unwrap_or(Ok(()))
}

// ===========================================================================
// 函数求值辅助
// ===========================================================================

/// 值类型错误快捷构造
pub(crate) fn value_err(msg: impl Into<String>) -> ExprError {
    ExprError::Value(msg.into())
}

/// 第 idx 个参数求值（越界 → 值类型错误）
fn eval_arg<G: Graph>(
    args: &[Expr],
    idx: usize,
    fname: &str,
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<Term, ExprError> {
    args.get(idx)
        .ok_or_else(|| value_err(format!("{fname} requires {} argument(s)", idx + 1)))
        .and_then(|e| eval_expr(e, row, ctx))
}

/// 数值参数求值（SPARQL 数值字面量；非数值 → 错误）
fn num_arg<G: Graph>(e: &Expr, row: &Bindings, ctx: &ExecCtx<'_, G>) -> Result<f64, ExprError> {
    let t = eval_expr(e, row, ctx)?;
    num(&t).map(|n| n.value.as_f64())
}

/// 字符串函数参数（plain/lang 字面量取词法；typed 字面量（如 xsd:integer 7）/
/// IRI/bnode → 错误——W3C functions 套件 s7 整数字面量行 unbound 锚）
fn str_arg(t: &Term) -> Result<&str, ExprError> {
    match t {
        Term::Literal(l) if l.datatype.is_none() => Ok(&l.lexical),
        _ => Err(value_err("expected a string literal")),
    }
}

/// 字符串参数求值 + 取词法（返回所有权，避免借用临时 Term 的生命周期问题）
fn str_arg_ev<G: Graph>(
    args: &[Expr],
    idx: usize,
    fname: &str,
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<String, ExprError> {
    let t = eval_arg(args, idx, fname, row, ctx)?;
    str_arg(&t).map(|s| s.to_string())
}

/// 取 Literal 的 lang（非 Literal → None；仅字符串函数内使用，词法已校验）
fn lang_of(t: &Term) -> Option<String> {
    match t {
        Term::Literal(l) => l.lang.clone(),
        _ => None,
    }
}

/// REGEX/REPLACE 的 flags 参数（可选第 3/4 参；非字符串 → 错误）
fn flags_arg<G: Graph>(
    args: &[Expr],
    fname: &str,
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<String, ExprError> {
    let idx = if fname == "REPLACE" { 3 } else { 2 };
    if args.len() > idx {
        let t = eval_expr(&args[idx], row, ctx)?;
        str_arg(&t).map(|s| s.to_string())
    } else {
        Ok(String::new())
    }
}

/// XPath 正则 → Rust regex（ADR-J2 近似）：flags 'i'/'s'/'m'/'x' 内联为
/// `(?imsx)` 前缀；其余 flag 字符 → 错误。XPath/XSD 正则语法差异（\p{L} 类、
/// 懒惰量词等）以 W3C 套件实测为准，未转绿用例逐条回挂豁免（军规 H）。
fn build_regex(pattern: &str, flags: &str) -> Result<Regex, ExprError> {
    let mut inline = String::new();
    for c in flags.chars() {
        match c {
            'i' | 's' | 'm' | 'x' => inline.push(c),
            _ => return Err(value_err(format!("unsupported regex flag '{c}'"))),
        }
    }
    let pat = if inline.is_empty() {
        pattern.to_string()
    } else {
        format!("(?{inline}){pattern}")
    };
    Regex::new(&pat).map_err(|e| value_err(format!("invalid regex: {e}")))
}

/// RFC 4647 basic language range 匹配（大小写不敏感；'*' 匹配任意非空标签；
/// 范围子标签前缀匹配——'en' 匹配 'en-US'，'en-US' 不匹配 'en'）
fn lang_matches(tag: &str, range: &str) -> bool {
    let tag = tag.to_ascii_lowercase();
    let range = range.to_ascii_lowercase();
    if range == "*" {
        return !tag.is_empty();
    }
    if range.is_empty() {
        return tag.is_empty();
    }
    tag == range || tag.starts_with(&format!("{range}-"))
}

/// XPath fn:substring（F&O 3.1）：round 起止位，1-based；越界按规范裁剪。
/// 批 J T1 评审修复（C-1/A-M-3/B-M-7）：
/// - NaN 起点/长度 → 空串（F&O：NaN 参与即零长串）；
/// - -inf 起点经 Rust saturating cast → i64::MIN，max(1) 钳位到 1（F&O 语义）；
/// - 起止加法全程 saturating——`SUBSTR('abc', 1, i64::MAX)` 不再溢出 panic；
///   越界长度按规范裁剪（超出串长 → 空串）。
fn xpath_substring(s: &str, start: f64, len: Option<f64>) -> String {
    let chars: Vec<char> = s.chars().collect();
    let slen = chars.len() as i64;
    if start.is_nan() || len.is_some_and(|l| l.is_nan()) {
        return String::new();
    }
    let start_r = round_xpath(start) as i64;
    if start_r > slen {
        return String::new();
    }
    let end_r = match len {
        None => i64::MAX,
        Some(l) => start_r.saturating_add(round_xpath(l) as i64),
    };
    if end_r < 1 {
        return String::new();
    }
    let from = (start_r.max(1) - 1) as usize;
    let to = (end_r.min(slen + 1) - 1) as usize;
    if to <= from || from >= chars.len() {
        return String::new();
    }
    chars[from..to.min(chars.len())].iter().collect()
}

/// XPath fn:round：半数向正无穷（round(2.5)=3，round(-2.5)=-2）
fn round_xpath(x: f64) -> f64 {
    let floor = x.floor();
    floor + if x - floor >= 0.5 { 1.0 } else { 0.0 }
}

/// 日期函数参数：须为 xsd:dateTime 字面量且词法可解析
fn date_arg(t: &Term) -> Result<DateTime, ExprError> {
    let Term::Literal(l) = t else {
        return Err(value_err("date function requires an xsd:dateTime literal"));
    };
    if l.datatype.as_ref().map(|d| d.0.as_str()) != Some(XSD_DATETIME) {
        return Err(value_err("date function requires an xsd:dateTime literal"));
    }
    DateTime::parse(&l.lexical).ok_or_else(|| value_err("invalid xsd:dateTime lexical"))
}

/// 时区偏移 → xsd:dayTimeDuration 词法（±hh:mm；0 → PT0S）
fn duration_from_offset(offset_minutes: i32) -> String {
    if offset_minutes == 0 {
        return "PT0S".into();
    }
    let sign = if offset_minutes < 0 { "-" } else { "" };
    let m = offset_minutes.abs();
    let h = m / 60;
    let mm = m % 60;
    if mm == 0 {
        format!("{sign}PT{h}H")
    } else {
        format!("{sign}PT{h}H{mm}M")
    }
}

/// isNumeric：typed 数值判定（isNumeric('42') = false——plain string 非数值）
fn is_numeric(t: &Term) -> bool {
    let Term::Literal(l) = t else {
        return false;
    };
    let dt = l.datatype.as_ref().map(|d| d.0.as_str());
    matches!(
        dt,
        Some(XSD_INTEGER) | Some(XSD_DECIMAL) | Some(XSD_DOUBLE) | Some(XSD_FLOAT)
    ) && l.lexical.trim().parse::<f64>().is_ok()
}

/// 数值函数参数：term_as_num 包装为 Result
fn num(t: &Term) -> Result<Num, ExprError> {
    term_as_num(t).ok_or_else(|| value_err("expected a numeric literal"))
}

// ===========================================================================
// cast 6（ADR-J1 分层 4；口径以 W3C cast 子套件 .srx 期望实测校准）
// ===========================================================================

/// xsd:integer：typed boolean → 1/0；typed 数值 → 向零截断（cast-int.srx 锚：
/// 2.5→2、-2.5→-2、1.25→1、-7.875→-7——截断非 round）；plain/xsd:string →
/// 词法须为合法整数词法（"1.5"、"0E1" → 错误，与 s05/s07/s08 期望一致）
fn cast_integer(t: &Term) -> Result<Term, ExprError> {
    let Term::Literal(l) = t else {
        return Err(value_err("xsd:integer cast requires a literal"));
    };
    let dt = l.datatype.as_ref().map(|d| d.0.as_str());
    let lex = l.lexical.trim();
    // 批 Q2（Debt #64）：integer 输入 >i128 → BigInt 精确直出（旧「integer
    // lexical out of range」面收口）；decimal 输入经精确塔向零截断；
    // double/float 输入 f64 截断通路保持（f64 源精度面钉档）
    match dt {
        Some(XSD_BOOLEAN) => match lex {
            "true" | "1" => Ok(int_literal(1)),
            "false" | "0" => Ok(int_literal(0)),
            _ => Err(value_err("invalid boolean lexical")),
        },
        Some(XSD_INTEGER) => {
            if !is_integer_lexical(lex) {
                return Err(value_err("invalid integer lexical"));
            }
            Ok(integer_term(
                lex.parse::<BigInt>()
                    .map_err(|_| value_err("invalid integer lexical"))?,
            ))
        }
        Some(XSD_DECIMAL) => {
            let d = Decimal::parse(lex).ok_or_else(|| value_err("invalid numeric lexical"))?;
            Ok(integer_term(d.trunc_int()))
        }
        Some(XSD_DOUBLE) | Some(XSD_FLOAT) => {
            let v: f64 = lex
                .parse()
                .map_err(|_| value_err("invalid numeric lexical"))?;
            Ok(int_literal_i128(v.trunc() as i128))
        }
        // plain / xsd:string / lang：严格整数词法（无小数点/指数）
        _ => {
            if !is_integer_lexical(lex) {
                return Err(value_err("invalid integer lexical"));
            }
            Ok(integer_term(
                lex.parse::<BigInt>()
                    .map_err(|_| value_err("invalid integer lexical"))?,
            ))
        }
    }
}

/// xsd:string：IRI → 其串；Literal → 词法（boolean → 规范 "true"/"false"，
/// 数值 → 规范词法（积分量 → 整数字符串，否则定点小数，cast-string.srx 锚）；
/// plain 原样）。批 J T1 评审修复（B-M-6）：xsd:integer 输入走精确词法直出
/// ——f64 对 >2^53 丢精度（xsd:string(9007199254740993) 旧产出
/// "9007199254740992" 红）；批 M 起 i128 通路（超 i128 回退 f64 既有行为）
fn cast_string(t: &Term) -> Result<Term, ExprError> {
    let lex = match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::Literal(l) => match l.datatype.as_ref().map(|d| d.0.as_str()) {
            Some(XSD_BOOLEAN) => match l.lexical.trim() {
                "true" | "1" => "true".into(),
                "false" | "0" => "false".into(),
                _ => return Err(value_err("invalid boolean lexical")),
            },
            Some(XSD_INTEGER) => {
                // 批 Q2（Debt #64）：BigInt 无界词法直出（旧 >i128 回退 f64 丢位面收口）
                let lex = l.lexical.trim();
                if !is_integer_lexical(lex) {
                    return Err(value_err("invalid integer lexical"));
                }
                lex.parse::<BigInt>()
                    .map(|v| v.to_string())
                    .map_err(|_| value_err("invalid integer lexical"))?
            }
            Some(XSD_DECIMAL) => {
                // 批 Q2：精确塔规范词法（fmt_num 形态：整数值不带小数点）
                Decimal::parse(l.lexical.trim())
                    .map(|d| d.to_lexical_fn())
                    .ok_or_else(|| value_err("invalid numeric lexical"))?
            }
            Some(XSD_DOUBLE) | Some(XSD_FLOAT) => {
                let v: f64 = l
                    .lexical
                    .trim()
                    .parse()
                    .map_err(|_| value_err("invalid numeric lexical"))?;
                fmt_num(v)
            }
            _ => l.lexical.clone(),
        },
        _ => return Err(value_err("xsd:string cast requires a literal or IRI")),
    };
    Ok(str_lit(lex, None))
}

/// xsd:boolean：plain/xsd:string 仅接受 "true"/"false"/"1"/"0" 四词法
/// （"0.0"/"1.5"/"13" → 错误，cast-bool.srx s05/s08/s11 锚）；typed 数值按 EBV；
/// typed boolean 原样（非规范 "0" → false）
fn cast_boolean(t: &Term) -> Result<Term, ExprError> {
    let b = match t {
        Term::Literal(l) => {
            let dt = l.datatype.as_ref().map(|d| d.0.as_str());
            let lex = l.lexical.trim();
            match dt {
                Some(XSD_BOOLEAN) => match lex {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    _ => return Err(value_err("invalid boolean lexical")),
                },
                Some(XSD_INTEGER) | Some(XSD_DECIMAL) | Some(XSD_DOUBLE) | Some(XSD_FLOAT) => {
                    // 批 Q2：ill-typed 数值词法 → 错误（词法校验轮）；Float 臂
                    // v != 0.0 逐字保持（NaN → true 既有口径钉档）
                    match probe_num(t) {
                        NumProbe::Num(n) => match &n.value {
                            NumValue::Int(i) => *i != 0,
                            NumValue::Big(b) => !b.is_zero(),
                            NumValue::Dec(d) => !d.is_zero(),
                            NumValue::Float(v) => *v != 0.0,
                        },
                        _ => return Err(value_err("invalid numeric lexical")),
                    }
                }
                _ => match lex {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    _ => return Err(value_err("invalid boolean lexical")),
                },
            }
        }
        _ => return Err(value_err("xsd:boolean cast requires a literal")),
    };
    Ok(bool_term(b))
}

// 合法 xsd:decimal 词法见 exec::numtower::is_decimal_lexical（批 Q2 单源化——
// 无指数，"0E1"/"-10.2E3" → 非法，cast-decimal.srx s03/s07/s10 锚）

/// 合法 xsd:double 词法：可选符号 + 十进制/科学计数；排除 inf/nan 字母形态
fn is_double_lexical(s: &str) -> bool {
    let b = s.as_bytes();
    let n = b.len();
    let mut i = 0;
    if i < n && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut digits = 0;
    while i < n && b[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < n && b[i] == b'.' {
        i += 1;
        while i < n && b[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if i < n && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < n && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let mut exp_digits = 0;
        while i < n && b[i].is_ascii_digit() {
            i += 1;
            exp_digits += 1;
        }
        if exp_digits == 0 {
            return false;
        }
    }
    i == n
}

/// xsd:decimal：typed 数值 → 定点规范词法；plain/xsd:string → 严格 decimal 词法。
/// 批 J T1 评审修复（B-M-6）：xsd:integer 输入走精确词法直出
/// （f64 对 >2^53 丢精度：xsd:decimal(9007199254740993) 旧产出
/// 9007199254740992 红）；批 M 起 i128 通路（超 i128 回退 f64 既有行为）
/// xsd:decimal：typed 数值 → 定点规范词法；plain/xsd:string → 严格 decimal 词法。
/// 批 Q2（Debt #64）：integer/decimal 输入经精确塔（BigInt/Decimal 直出——
/// 旧 >i128 回退 f64 面收口）；double/float 输入 f64 通路保持
fn cast_decimal(t: &Term) -> Result<Term, ExprError> {
    let Term::Literal(l) = t else {
        return Err(value_err("xsd:decimal cast requires a literal"));
    };
    let dt = l.datatype.as_ref().map(|d| d.0.as_str());
    let lex = l.lexical.trim();
    match dt {
        Some(XSD_BOOLEAN) => match lex {
            // 既有口径：boolean → 1.0/0.0（num_term fmt_decimal 形态）
            "true" | "1" => Ok(num_term(1.0, NumFamily::Dec)),
            "false" | "0" => Ok(num_term(0.0, NumFamily::Dec)),
            _ => Err(value_err("invalid boolean lexical")),
        },
        Some(XSD_INTEGER) => {
            // 既有形态：integer → decimal 词法直出不补 ".0"（cast-decimal.srx 锚）
            if !is_integer_lexical(lex) {
                return Err(value_err("invalid integer lexical"));
            }
            let v: BigInt = lex
                .parse()
                .map_err(|_| value_err("invalid integer lexical"))?;
            Ok(Term::Literal(Literal {
                lexical: v.to_string(),
                datatype: Some(NamedNode::new(XSD_DECIMAL)),
                lang: None,

                dir: None,
            }))
        }
        Some(XSD_DECIMAL) => {
            let d = Decimal::parse(lex).ok_or_else(|| value_err("invalid numeric lexical"))?;
            Ok(dec_term(&d))
        }
        Some(XSD_DOUBLE) | Some(XSD_FLOAT) => {
            let v: f64 = lex
                .parse()
                .map_err(|_| value_err("invalid numeric lexical"))?;
            Ok(num_term(v, NumFamily::Dec))
        }
        _ => {
            let d = Decimal::parse(lex).ok_or_else(|| value_err("invalid decimal lexical"))?;
            Ok(dec_term(&d))
        }
    }
}

/// xsd:double / xsd:float（cast 6 面第六型双分派）：数值/字符串 → f64；
/// 词法按 fmt_num（积分量 → 整数字符串；否则定点小数）——W3C 套件侧按
/// 数值比较（runner norm_literal_parts f64 12 位有效数字），词法形态自由
fn cast_float_like(t: &Term, out_dt: &str) -> Result<Term, ExprError> {
    let Term::Literal(l) = t else {
        return Err(value_err("cast requires a literal"));
    };
    let dt = l.datatype.as_ref().map(|d| d.0.as_str());
    let lex = l.lexical.trim();
    let v: f64 = match dt {
        Some(XSD_BOOLEAN) => match lex {
            "true" | "1" => 1.0,
            "false" | "0" => 0.0,
            _ => return Err(value_err("invalid boolean lexical")),
        },
        _ => {
            if !is_double_lexical(lex) {
                return Err(value_err("invalid numeric lexical"));
            }
            lex.parse()
                .map_err(|_| value_err("invalid numeric lexical"))?
        }
    };
    Ok(Term::Literal(Literal {
        lexical: fmt_num(v),
        datatype: Some(NamedNode::new(out_dt)),
        lang: None,

        dir: None,
    }))
}

/// 数值规范词法：积分量 → 整数字符串（含符号）；否则最短定点小数
/// （cast-string.srx 口径：integer 1 → "1"、decimal 1.0 → "1"、float 1.25 → "1.25"）
fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        (v as i64).to_string()
    } else {
        fmt_decimal(v)
    }
}

// ===========================================================================
// 非确定函数（ADR-J6：实现但豁免保留至实测转绿才摘）
// ===========================================================================

/// 时间种子 + 调用计数器混合（SplitMix64 三回混洗）——每次调用不同值。
/// 批 AG（ADR-AG2）：wasm32 无 OS 时钟（SystemTime::now panic）——时间分量
/// 置 0，仅计数器混洗（跨调用仍互异、跨进程序列确定；原生行为不变）
static PRNG_COUNTER: AtomicU64 = AtomicU64::new(0);
fn rand_u64() -> u64 {
    #[cfg(target_arch = "wasm32")]
    let nanos: u64 = 0;
    #[cfg(not(target_arch = "wasm32"))]
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos
        ^ PRNG_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    x
}

/// [0,1) 的 xsd:double（53 位随机尾数）
fn rand_unit() -> f64 {
    ((rand_u64() >> 11) as f64) / (1u64 << 53) as f64
}

/// UUID v4 字符串（8-4-4-4-12 小写十六进制）
fn uuid_v4() -> String {
    let r1 = rand_u64().to_be_bytes();
    let r2 = rand_u64().to_be_bytes();
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&r1);
    b[8..].copy_from_slice(&r2);
    b[6] = (b[6] & 0x0F) | 0x40; // version 4
    b[8] = (b[8] & 0x3F) | 0x80; // variant 10xx
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

/// EXISTS 判定（批 J T2 重写，替代兼容行近似）：
/// ① 捕获避免代入——外层行绑定代入内嵌模式（SPARQL 1.1 §18.6 substitute 语义；
///    内层 BIND 目标与外层同名时重命名防捕获，BIND 遮蔽负例见 spq_j_exists_substitution_shadow）；
/// ② 活动图传播——内嵌模式按 ctx.active_graph 计划（GRAPH <g> 内 EXISTS 在该图
///    求值，W3C exists03 锚）；
/// ③ GRAPH ?g 逐图迭代时图变量已绑入行——active_graph 为 Variable 时按行内绑定
///    解析为具体命名图（代入 + 传播一体，I-5 防法）。
/// 批 J T1：execute Result 化后，模式内 UnknownFunction 亦查询级传播
fn exists_match<G: Graph>(
    p: &GraphPattern,
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<bool, ExprError> {
    // 批 K T2（Debt #57 护栏路线，ADR-K3）：EXISTS 求值计数——单次查询总预算
    // （with_active_graph 影子共享同一计数器），超 MAX_EXISTS_EVALS →
    // ResourceLimit 静态传播（查询级拒查 400 语义，不逐行回落为 false）。
    // 剖析实证（spq_k_exists_profile 头注）：execute 段占 99.2~99.5% 且超线性
    // （O(行×数据集) 无索引点查）——缓存路线收益不成立，预算护栏收口病态放大
    let prev = ctx
        .exists_evals
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if prev >= ctx.max_exists_evals {
        return Err(ExprError::ResourceLimit(format!(
            "EXISTS evaluations exceed budget {} (debt #57 guard, batch K T2)",
            ctx.max_exists_evals
        )));
    }
    // 批 L T3（Debt #59②，ADR-L2）：执行级墙钟检查点①——计数护栏只收口调用
    // 次数，不封顶单 call 成本超线性增长下的墙钟（200k × µs~ms/call 可达数十秒
    // CPU，病态查询预算内慢查询 DoS 面）；exists_match 每调用一查（µs 级调用
    // 粒度足够细），超 deadline → ResourceLimit 同通道静态传播
    if WallInstant::now() > ctx.exec_deadline {
        return Err(ExprError::ResourceLimit(
            "execution wall-clock budget exceeded (debt #59 guard, batch L T3)".to_string(),
        ));
    }
    // 活动图解析：GRAPH ?g 上下文按当前行内 ?g 绑定取具体图（逐图迭代的当前图）
    let active = match &ctx.active_graph {
        GraphName::Variable(v) => match row.get(&v.0) {
            Some(Term::NamedNode(n)) => GraphName::Named(n.clone()),
            // 图变量绑非 IRI → GRAPH <非IRI> 非法，恒无解
            Some(_) => return Ok(false),
            None => GraphName::Variable(v.clone()),
        },
        other => other.clone(),
    };
    // 捕获避免代入（外层行 → 内嵌模式；BIND 遮蔽外层同名变量时重命名防捕获）
    // EXISTS 侧子查询独立作用域（Debt #50 / ADR-T7，Jena 实证）——penetrate=false
    let sub = substitute_pattern(p, row, false);
    // EXISTS 内嵌模式经 plan_with_graph 独立计划（Result 仅为能力性错误通道：
    // Unsupported 等；链长面已由 parser MAX_PATTERN_DEPTH/MAX_EXPR_DEPTH 解析期
    // 收口 + MAX_EXEC_DEPTH 执行兜底——批 K T1 移除 plan 链长护栏，T2 双审修复
    // A-M-2 回刷本段「自带链长护栏/>512」旧述）。失败 → Value 错误，EXISTS 按
    // false 语义由上层回落——Debt #57 同面（每行 clone 重计划，计数护栏见入口）
    let op = plan_with_graph(&sub, &active)
        .map_err(|e| ExprError::Value(format!("EXISTS inner pattern: {e}")))?;
    let rows = execute(&op, ctx)?;
    if row.is_empty() {
        return Ok(!rows.is_empty());
    }
    // 代入后内嵌执行行不再含外层行变量（影子变量/模式自由变量除外），
    // 兼容判定防御性保留（共享变量通常为空 → 恒真）
    Ok(rows.iter().any(|r| compatible(r, row)))
}

/// pre-binding 代入（批 N T1，Debt #14 委托通路，ADR-N2'）：SHACL §6.4.1
/// pre-binding = 概念代入语义——种子变量全模式（含 FILTER/BIND/子查询内层）
/// 替换为常量 Term（复用 EXISTS substitute 设施：捕获避免第一遍遮蔽表在
/// lint 拒绝重绑定后恒空，无捕获面）+ 每种子变量外裹 Extend 常量回填
/// （代入后行内不再含该变量，Extend 恢复绑定使结果行携带种子——投影/委托方
/// 回读 $this/$value 依赖此）。SPQ-112 锁
///
/// 已知边界（T1 双审 A 残留探针实证留档，不修）：种子变量横跨 MINUS 双臂时
/// 代入使该变量从模式消失 → MINUS 共享变量分析空交 → 不剔除（概念 pre-binding
/// 的双臂共享变量语义丢失）。SHACL-SPARQL 面由 lint 拒 MINUS（I-1 规则表）
/// 天然规避；通用 prebound API 消费方须知此分叉。
pub fn substitute_prebound(p: &GraphPattern, seed: &Bindings) -> GraphPattern {
    // 批 T T10 收窄（ADR-T7 修订）：SHACL pre-binding 穿透子查询（W3C
    // pre-binding-007 硬证据：嵌套 SELECT 内 FILTER($this=…) 须命中，
    // 期望 conforms=false）——与 EXISTS 侧 #50 独立作用域（Jena 实证）分叉，
    // 两语义面各自套件锚定，不再同径收口。
    let mut out = substitute_pattern(p, seed, true);
    for (var, term) in seed {
        out = GraphPattern::Extend {
            inner: Box::new(out),
            var: Variable(var.clone()),
            expr: Expr::Term(term.clone()),
        };
    }
    out
}

/// 捕获避免代入（批 J T2，SPARQL 1.1 §18.6 substitute）：外层行绑定代入内嵌模式。
/// 防捕获（I-5）：内嵌模式内 BIND 目标与外层行同名时，目标重命名为新变量——
/// 遮蔽表**第一遍全量收集**（组序折叠使 Filter/Join 成为包裹节点，表达式求值序
/// 与组序相反：`{ BIND … FILTER(?x=…) }` 折叠为 Filter{inner: Extend}，若边遍历
/// 边登记，Filter 表达式会先于 BIND 登记被误代——先收集后代入保证「BIND 后引用」
/// 见新名），同组后续引用一并改名；BIND 表达式内同名引用按外层值代入（表达式
/// 求值先于绑定，不属遮蔽作用域）。Values/Group/Subquery 的绑定位置变量不代入
/// （其遮蔽语义与 BIND 同族，v1 近似）。
fn substitute_pattern(
    p: &GraphPattern,
    row: &Bindings,
    penetrate_subqueries: bool,
) -> GraphPattern {
    let mut shadows: HashMap<String, String> = HashMap::new();
    let mut counter = 0usize;
    // 第一遍：全量收集与外层行同名的 BIND 目标 → 新名表
    collect_shadows(p, row, &mut shadows, &mut counter);
    // 第二遍：按完整遮蔽表代入（遮蔽名 → 新名；行内绑定 → 常量项）
    substitute_pat(p, row, &shadows, penetrate_subqueries)
}

/// 遮蔽表收集（第一遍）：遍历图模式/表达式，登记与外层行同名的 BIND 目标
/// （嵌套 EXISTS/NotExists 内嵌模式同族收集——同组遮蔽表流入嵌套组按新名接续）。
/// 批 K T1 迭代化（ADR-K1）：左脊柱 {Filter, Extend, Join-left, Union-left,
/// Minus-left, LeftJoin-left} while-let 下行 + `.rev()` 回溯——**登记顺序不变式**
/// （与递归版逐例同序，counter 编号序一致）：
/// ① Filter 帧 expr 在**下行时**先收集再下 inner（递归版 L2373-2376 同序）；
/// ② Extend 帧「下行时先登自身 var」+「回溯时 collect_expr_shadows(expr)」
/// （递归版：先登 var → 递归 inner → expr，L2399-2406 同序）；
/// ③ LeftJoin/Join/Union/Minus 右支 + expr 在**回溯时**收集（递归版：先递归
/// left → 右支 → expr，L2377-2395 同序）。
/// Graph/Subquery/Group/Project/Distinct/Reduced/OrderBy/Slice/Service 内层
/// 递归保留（组嵌套/子查询 parser MAX_PARSE_DEPTH=128 封顶有界面）。
fn collect_shadows(
    p: &GraphPattern,
    row: &Bindings,
    shadows: &mut HashMap<String, String>,
    counter: &mut usize,
) {
    enum Frame<'a> {
        ExtendExpr(&'a Expr),
        RightWithExpr {
            right: &'a GraphPattern,
            expr: Option<&'a Expr>,
        },
        RightOnly(&'a GraphPattern),
    }
    let mut spine: Vec<Frame> = Vec::new();
    let mut tail = p;
    loop {
        match tail {
            GraphPattern::Filter { expr, inner } => {
                // ① Filter expr 下行时收集（与递归版同序）
                collect_expr_shadows(expr, row, shadows, counter);
                tail = inner;
            }
            GraphPattern::Extend { inner, var, expr } => {
                // ② 下行时先登自身 var（与递归版同序）；expr 回溯时收集
                if row.contains_key(&var.0) && !shadows.contains_key(&var.0) {
                    *counter += 1;
                    shadows.insert(var.0.clone(), format!("{}_$_b{}", var.0, counter));
                }
                spine.push(Frame::ExtendExpr(expr));
                tail = inner;
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                // ③ 右支 + expr 回溯时收集（与递归版同序）
                spine.push(Frame::RightWithExpr {
                    right,
                    expr: expr.as_ref(),
                });
                tail = left;
            }
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::Minus(l, r)
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                spine.push(Frame::RightOnly(r));
                tail = l;
            }
            _ => break,
        }
    }
    // 脊柱底（非脊柱节点）：原其余臂（递归有界）
    collect_shadows_leaf(tail, row, shadows, counter);
    // 回溯段：rev = 最内层先应用（与递归展开序同构）
    for f in spine.into_iter().rev() {
        match f {
            Frame::ExtendExpr(e) => collect_expr_shadows(e, row, shadows, counter),
            Frame::RightWithExpr { right, expr } => {
                collect_shadows(right, row, shadows, counter);
                if let Some(e) = expr {
                    collect_expr_shadows(e, row, shadows, counter);
                }
            }
            Frame::RightOnly(r) => collect_shadows(r, row, shadows, counter),
        }
    }
}

/// collect_shadows 脊柱底（非脊柱节点）：原 match 其余臂
fn collect_shadows_leaf(
    p: &GraphPattern,
    row: &Bindings,
    shadows: &mut HashMap<String, String>,
    counter: &mut usize,
) {
    match p {
        GraphPattern::Graph { inner, .. } => collect_shadows(inner, row, shadows, counter),
        GraphPattern::Subquery { algebra, .. } => collect_shadows(algebra, row, shadows, counter),
        GraphPattern::Group { inner, .. } => collect_shadows(inner, row, shadows, counter),
        GraphPattern::Project { inner, .. } => collect_shadows(inner, row, shadows, counter),
        GraphPattern::Distinct(inner) => collect_shadows(inner, row, shadows, counter),
        GraphPattern::Reduced(inner) => collect_shadows(inner, row, shadows, counter),
        GraphPattern::OrderBy { inner, conditions } => {
            collect_shadows(inner, row, shadows, counter);
            for (e, _) in conditions {
                collect_expr_shadows(e, row, shadows, counter);
            }
        }
        GraphPattern::Slice { inner, .. } => collect_shadows(inner, row, shadows, counter),
        GraphPattern::Service { inner, .. } => collect_shadows(inner, row, shadows, counter),
        // Bgp/Path/Values/Empty：无 BIND 目标；脊柱六形态不可达（已展开），递归等价性防御
        GraphPattern::Filter { .. }
        | GraphPattern::Extend { .. }
        | GraphPattern::LeftJoin { .. }
        | GraphPattern::Join(..)
        | GraphPattern::Union(..)
        | GraphPattern::Minus(..)
        | GraphPattern::SemiJoin { .. }
        | GraphPattern::AntiJoin { .. } => collect_shadows(p, row, shadows, counter),
        _ => {}
    }
}

/// 表达式内遮蔽收集（嵌套 EXISTS/NotExists 递归进图模式）
fn collect_expr_shadows(
    e: &Expr,
    row: &Bindings,
    shadows: &mut HashMap<String, String>,
    counter: &mut usize,
) {
    match e {
        Expr::Variable(_) | Expr::Term(_) => {}
        Expr::Not(a) => collect_expr_shadows(a, row, shadows, counter),
        Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Eq(a, b)
        | Expr::Ne(a, b)
        | Expr::Lt(a, b)
        | Expr::Le(a, b)
        | Expr::Gt(a, b)
        | Expr::Ge(a, b)
        | Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b) => {
            collect_expr_shadows(a, row, shadows, counter);
            collect_expr_shadows(b, row, shadows, counter);
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                collect_expr_shadows(a, row, shadows, counter);
            }
        }
        Expr::Exists(p) => collect_shadows(p, row, shadows, counter),
        Expr::NotExists(p) => collect_shadows(p, row, shadows, counter),
    }
}

/// 图模式代入（第二遍：按完整遮蔽表）。
/// 批 K T1 迭代化（ADR-K1，Debt #56 根治）：左脊柱 {Filter, Extend, Join-left,
/// Union-left, Minus-left, LeftJoin-left} while-let 下行 + `.rev()` 自底向上重建。
/// **遮蔽表不变式**（与递归版逐字等价）：
/// - Extend 帧 expr_shadows ≡ inner_shadows（递归版两份克隆内容相同，均为「当前表
///   减自身 var」——批次 base e902caa 前 L2537-2540 行号留档）→ 迭代版下行时
///   增量维护唯一 `current` 表：每经
///   Extend 帧先取 new_var（current 未减自身时查表，与递归版同），再
///   `current.remove(var)`，随后 expr 以减后表代入（= 递归版 expr_shadows），
///   inner 继续以下行后的 current 代入（= 递归版 inner_shadows）——逐层同构；
/// - Filter/LeftJoin/Join/Union/Minus 帧的 expr 与右支在**下行时**以该层 current
///   急切代入（代入为纯函数、递归版左右支共用同一只读表，求值次序无关；该层
///   current 内容 = 递归版传至该节点的表——仅被上方 Extend 帧减量）；
/// - 右支代入经 substitute_pat 递归（自身脊柱迭代）：右支深链需花括号右嵌套
///   （parser UNION 折叠左结合迭代，组嵌套 MAX_PARSE_DEPTH=128 封顶）有界。
///
/// Graph/Subquery/Group/Project/Slice 等叶臂内层递归保留（组嵌套/子查询有界面）。
fn substitute_pat(
    p: &GraphPattern,
    row: &Bindings,
    shadows: &HashMap<String, String>,
    penetrate_subqueries: bool,
) -> GraphPattern {
    /// 脊柱帧：携带下行时已代入的构件（与递归版对应臂逐字对照）
    enum SubFrame {
        Filter(Expr),
        Extend {
            var: Variable,
            expr: Expr,
        },
        LeftJoinRight {
            right: GraphPattern,
            expr: Option<Expr>,
        },
        JoinRight(GraphPattern),
        UnionRight(GraphPattern),
        MinusRight(GraphPattern),
        SemiJoinRight {
            right: GraphPattern,
            anti: bool,
        },
    }
    let mut current: HashMap<String, String> = shadows.clone();
    let mut spine: Vec<SubFrame> = Vec::new();
    let mut tail = p;
    loop {
        match tail {
            GraphPattern::Filter { expr, inner } => {
                // 下行时以当前表代入 expr（递归版同表同序）
                let e = substitute_expr(expr, row, &current, penetrate_subqueries);
                spine.push(SubFrame::Filter(e));
                tail = inner;
            }
            GraphPattern::Extend { inner, var, expr } => {
                // ① new_var 先于减量查表（与递归版同序，批次 base 行号留档见头注释）
                let new_var = current
                    .get(&var.0)
                    .map(|fresh| Variable(fresh.clone()))
                    .unwrap_or_else(|| var.clone());
                // ② 减自身遮蔽名（递归版 expr_shadows/inner_shadows 的 remove）
                current.remove(&var.0);
                // ③ expr 以减后表代入（递归版 expr_shadows 语义）
                let e = substitute_expr(expr, row, &current, penetrate_subqueries);
                spine.push(SubFrame::Extend {
                    var: new_var,
                    expr: e,
                });
                tail = inner;
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                // 右支 + expr 下行时以该层 current 急切代入（等价论证见头注释）
                let r = substitute_pat(right, row, &current, penetrate_subqueries);
                let e = expr
                    .as_ref()
                    .map(|x| substitute_expr(x, row, &current, penetrate_subqueries));
                spine.push(SubFrame::LeftJoinRight { right: r, expr: e });
                tail = left;
            }
            GraphPattern::Join(l, r) => {
                let rs = substitute_pat(r, row, &current, penetrate_subqueries);
                spine.push(SubFrame::JoinRight(rs));
                tail = l;
            }
            GraphPattern::Union(l, r) => {
                let rs = substitute_pat(r, row, &current, penetrate_subqueries);
                spine.push(SubFrame::UnionRight(rs));
                tail = l;
            }
            GraphPattern::Minus(l, r) => {
                let rs = substitute_pat(r, row, &current, penetrate_subqueries);
                spine.push(SubFrame::MinusRight(rs));
                tail = l;
            }
            GraphPattern::SemiJoin { left, right } => {
                let rs = substitute_pat(right, row, &current, penetrate_subqueries);
                spine.push(SubFrame::SemiJoinRight {
                    right: rs,
                    anti: false,
                });
                tail = left;
            }
            GraphPattern::AntiJoin { left, right } => {
                let rs = substitute_pat(right, row, &current, penetrate_subqueries);
                spine.push(SubFrame::SemiJoinRight {
                    right: rs,
                    anti: true,
                });
                tail = left;
            }
            _ => break,
        }
    }
    // 脊柱底（非脊柱节点）：原其余臂（递归有界），以累计减量后的 current 代入
    let mut acc = substitute_pat_leaf(tail, row, &current, penetrate_subqueries);
    // 自底向上重建：rev = 最内层先包裹（与递归展开序同构）
    for f in spine.into_iter().rev() {
        acc = match f {
            SubFrame::Filter(expr) => GraphPattern::Filter {
                expr,
                inner: Box::new(acc),
            },
            SubFrame::Extend { var, expr } => GraphPattern::Extend {
                inner: Box::new(acc),
                var,
                expr,
            },
            SubFrame::LeftJoinRight { right, expr } => GraphPattern::LeftJoin {
                left: Box::new(acc),
                right: Box::new(right),
                expr,
            },
            SubFrame::JoinRight(r) => GraphPattern::Join(Box::new(acc), Box::new(r)),
            SubFrame::UnionRight(r) => GraphPattern::Union(Box::new(acc), Box::new(r)),
            SubFrame::MinusRight(r) => GraphPattern::Minus(Box::new(acc), Box::new(r)),
            SubFrame::SemiJoinRight { right, anti } => {
                if anti {
                    GraphPattern::AntiJoin {
                        left: Box::new(acc),
                        right: Box::new(right),
                    }
                } else {
                    GraphPattern::SemiJoin {
                        left: Box::new(acc),
                        right: Box::new(right),
                    }
                }
            }
        };
    }
    acc
}

/// substitute_pat 脊柱底（非脊柱节点）：原 match 其余臂
fn substitute_pat_leaf(
    p: &GraphPattern,
    row: &Bindings,
    shadows: &HashMap<String, String>,
    penetrate_subqueries: bool,
) -> GraphPattern {
    match p {
        GraphPattern::Bgp(pats) => GraphPattern::Bgp(
            pats.iter()
                .map(|tp| substitute_triple(tp, row, shadows))
                .collect(),
        ),
        GraphPattern::Path {
            subject,
            path,
            object,
        } => GraphPattern::Path {
            subject: substitute_term_pat(subject, row, shadows),
            path: substitute_path(path, row, shadows),
            object: substitute_term_pat(object, row, shadows),
        },
        GraphPattern::Graph { graph, inner } => GraphPattern::Graph {
            graph: substitute_graph_name(graph, row, shadows),
            inner: Box::new(substitute_pat(inner, row, shadows, penetrate_subqueries)),
        },
        // VALUES 的绑定位置变量不代入（遮蔽语义同 BIND 族，v1 近似）；行值不受外层影响
        GraphPattern::Values { vars, rows } => GraphPattern::Values {
            vars: vars.clone(),
            rows: rows.clone(),
        },
        // 批 T ADR-T7（Debt #50 清偿）+ T10 收窄修订：子查询代入按调用面分流——
        // EXISTS 侧 = 独立作用域，外层绑定**不代入**（主流引擎口径——Jena 实证；
        // §18.6 字面递归读法偏离主流，W3C 套件无覆盖形态以行为锁钉版 SPQ-186/187）；
        // SHACL prebound 侧 = 穿透代入（W3C pre-binding-007 硬证据：嵌套 SELECT 内
        // FILTER($this=…) 须命中——ADR-T7 初版两侧同径过宽，门禁轮实证收窄）
        GraphPattern::Subquery {
            algebra,
            projection,
        } if penetrate_subqueries => GraphPattern::Subquery {
            algebra: Box::new(substitute_pat(algebra, row, shadows, penetrate_subqueries)),
            projection: projection.clone(),
        },
        GraphPattern::Subquery { .. } => p.clone(),
        GraphPattern::Group {
            inner,
            group_vars,
            aggregations,
        } => GraphPattern::Group {
            inner: Box::new(substitute_pat(inner, row, shadows, penetrate_subqueries)),
            group_vars: group_vars.clone(),
            // 聚合表达式内引用外层变量的形态极罕见，v1 不代入（clone 原样）
            aggregations: aggregations.clone(),
        },
        GraphPattern::Project { inner, projection } => GraphPattern::Project {
            inner: Box::new(substitute_pat(inner, row, shadows, penetrate_subqueries)),
            projection: projection.clone(),
        },
        GraphPattern::Distinct(inner) => GraphPattern::Distinct(Box::new(substitute_pat(
            inner,
            row,
            shadows,
            penetrate_subqueries,
        ))),
        GraphPattern::Reduced(inner) => GraphPattern::Reduced(Box::new(substitute_pat(
            inner,
            row,
            shadows,
            penetrate_subqueries,
        ))),
        GraphPattern::OrderBy { inner, conditions } => GraphPattern::OrderBy {
            inner: Box::new(substitute_pat(inner, row, shadows, penetrate_subqueries)),
            conditions: conditions
                .iter()
                .map(|(e, asc)| (substitute_expr(e, row, shadows, penetrate_subqueries), *asc))
                .collect(),
        },
        GraphPattern::Slice {
            inner,
            start,
            length,
        } => GraphPattern::Slice {
            inner: Box::new(substitute_pat(inner, row, shadows, penetrate_subqueries)),
            start: *start,
            length: *length,
        },
        GraphPattern::Service {
            silent,
            endpoint,
            inner,
        } => GraphPattern::Service {
            silent: *silent,
            endpoint: substitute_term_pat(endpoint, row, shadows),
            inner: Box::new(substitute_pat(inner, row, shadows, penetrate_subqueries)),
        },
        GraphPattern::Empty => GraphPattern::Empty,
        // 脊柱六形态不可达（已由 substitute_pat 展开），递归等价性防御
        GraphPattern::Filter { .. }
        | GraphPattern::Extend { .. }
        | GraphPattern::LeftJoin { .. }
        | GraphPattern::Join(..)
        | GraphPattern::Union(..)
        | GraphPattern::Minus(..)
        | GraphPattern::SemiJoin { .. }
        | GraphPattern::AntiJoin { .. } => substitute_pat(p, row, shadows, penetrate_subqueries),
    }
}

/// 三元组模式代入（s/o 为 TermPat，p 为 PredicatePat——变量谓语以
/// `PathExpr::Iri("?v")` 占位编码，批 H 约定）
fn substitute_triple(
    tp: &TriplePattern,
    row: &Bindings,
    shadows: &HashMap<String, String>,
) -> TriplePattern {
    TriplePattern {
        s: substitute_term_pat(&tp.s, row, shadows),
        p: substitute_predicate(&tp.p, row, shadows),
        o: substitute_term_pat(&tp.o, row, shadows),
    }
}

/// TermPat 代入（BGP 出现位，批 J T2 评审 M-1 语义模型定稿）：
/// 行内绑定 → 对应常量项（μ 代入优先——BGP 出现位恒按外层行 μ 值代入，不受 BIND
/// 目标遮蔽影响）；遮蔽名仅在行内无绑定时兜底改名（遮蔽表键 ⊆ 行键，实际不可达，
/// 防御性保留）；其余原样
fn substitute_term_pat(tp: &TermPat, row: &Bindings, shadows: &HashMap<String, String>) -> TermPat {
    match tp {
        TermPat::Var(v) => {
            match row.get(v) {
                Some(Term::NamedNode(n)) => TermPat::Iri(n.0.clone()),
                Some(Term::Literal(l)) => {
                    TermPat::Literal(l.lexical.clone(), l.datatype.clone(), l.lang.clone(), l.dir)
                }
                Some(Term::BlankNode(b)) => TermPat::BlankNode(b.clone()),
                // RDF-star 三元组项（v1 数据面不支持）——原样保留变量防误伤
                Some(Term::Triple(_)) => tp.clone(),
                None => {
                    if let Some(fresh) = shadows.get(v) {
                        return TermPat::Var(fresh.clone());
                    }
                    tp.clone()
                }
            }
        }
        _ => tp.clone(),
    }
}

/// 谓语代入：变量谓语（`?v` 占位编码）行内绑定 → 具名 IRI（绑非 IRI → 构造
/// 不可能命中的 IRI 词法，恒空；与 execute_scan 绑非 IRI 拒扫同语义）。μ 代入优先
/// （M-1：BGP 谓语位同三元组 s/o 位，遮蔽名仅兜底）
fn substitute_predicate(
    pp: &PredicatePat,
    row: &Bindings,
    shadows: &HashMap<String, String>,
) -> PredicatePat {
    match pp {
        PredicatePat::Iri(s) if s.starts_with('?') => {
            let v = &s[1..];
            match row.get(v) {
                Some(Term::NamedNode(n)) => PredicatePat::Iri(n.0.clone()),
                Some(Term::Literal(l)) => PredicatePat::Iri(l.lexical.clone()),
                Some(Term::BlankNode(b)) => PredicatePat::Iri(b.clone()),
                Some(Term::Triple(_)) | None => {
                    if let Some(fresh) = shadows.get(v) {
                        return PredicatePat::Iri(format!("?{fresh}"));
                    }
                    pp.clone()
                }
            }
        }
        // 批 R T6（SHC-152 暴露，SPQ-179 锁）：parser 变量谓语实际编码为
        // Path(Iri("?v"))（parser.rs Varb 臂）——上方 Iri("?v") 臂仅服务本函数
        // 遮蔽改名产物，parser 直产形态从未命中，$PATH 预绑自批 N 起静默未代入
        // （1.1 套件子集比对面遮蔽，未触发 FAIL）。本臂按同语义补齐：绑 IRI →
        // 常量谓语；绑非 IRI → 恒空词法；未绑 → 遮蔽改名兜底
        PredicatePat::Path(PathExpr::Iri(s)) if s.starts_with('?') => {
            let v = &s[1..];
            match row.get(v) {
                Some(Term::NamedNode(n)) => PredicatePat::Iri(n.0.clone()),
                Some(Term::Literal(l)) => PredicatePat::Iri(l.lexical.clone()),
                Some(Term::BlankNode(b)) => PredicatePat::Iri(b.clone()),
                Some(Term::Triple(_)) | None => {
                    if let Some(fresh) = shadows.get(v) {
                        return PredicatePat::Path(PathExpr::Iri(format!("?{fresh}")));
                    }
                    pp.clone()
                }
            }
        }
        _ => pp.clone(),
    }
}

/// 属性路径代入（路径内 `?v` 变量谓语占位同三元组谓语位；μ 代入优先，M-1 同则）
fn substitute_path(pe: &PathExpr, row: &Bindings, shadows: &HashMap<String, String>) -> PathExpr {
    match pe {
        PathExpr::Iri(s) if s.starts_with('?') => {
            let v = &s[1..];
            match row.get(v) {
                Some(Term::NamedNode(n)) => PathExpr::Iri(n.0.clone()),
                Some(Term::Literal(l)) => PathExpr::Iri(l.lexical.clone()),
                Some(Term::BlankNode(b)) => PathExpr::Iri(b.clone()),
                Some(Term::Triple(_)) | None => {
                    if let Some(fresh) = shadows.get(v) {
                        return PathExpr::Iri(format!("?{fresh}"));
                    }
                    pe.clone()
                }
            }
        }
        PathExpr::Iri(_) => pe.clone(),
        PathExpr::Sequence(a, b) => PathExpr::Sequence(
            Box::new(substitute_path(a, row, shadows)),
            Box::new(substitute_path(b, row, shadows)),
        ),
        PathExpr::Inverse(inner) => {
            PathExpr::Inverse(Box::new(substitute_path(inner, row, shadows)))
        }
        PathExpr::ZeroOrOne(inner) => {
            PathExpr::ZeroOrOne(Box::new(substitute_path(inner, row, shadows)))
        }
        PathExpr::ZeroOrMore(inner) => {
            PathExpr::ZeroOrMore(Box::new(substitute_path(inner, row, shadows)))
        }
        PathExpr::OneOrMore(inner) => {
            PathExpr::OneOrMore(Box::new(substitute_path(inner, row, shadows)))
        }
        PathExpr::Alternative(a, b) => PathExpr::Alternative(
            Box::new(substitute_path(a, row, shadows)),
            Box::new(substitute_path(b, row, shadows)),
        ),
        // 不可达防御臂——translate 不产出独立 GraphPattern::Path（路径三元组恒为
        // Bgp，批 D 约定），EXISTS 内代入经 substitute_predicate 的 `_ => pp.clone()`
        // 兜底（L2407）；保留防未来结构漂移（T3 双审 B I-2 注记）。NPS 成员恒为 IRI
        // （语法 PathOneInPropertySet ::= iri | 'a' | '^'(iri|'a')，解析期 `a` 已展开
        // 为 rdf:type），无变量可代入——原样保留（批 J T3）
        PathExpr::Negated { .. } => pe.clone(),
    }
}

/// GRAPH 子句代入：?g 行内绑定 → 具名图（绑非 IRI → 不可达图名恒空）。μ 代入
/// 优先（M-1：图名位同 BGP 出现位，遮蔽名仅兜底）
fn substitute_graph_name(
    gn: &GraphName,
    row: &Bindings,
    shadows: &HashMap<String, String>,
) -> GraphName {
    match gn {
        GraphName::Variable(v) => match row.get(&v.0) {
            Some(Term::NamedNode(n)) => GraphName::Named(n.clone()),
            // 非 IRI 图名非法：以不可达 IRI 命名 → 扫描恒空（v1 图名恒为 IRI）
            Some(_) => GraphName::Named(NamedNode::new("urn:rena:invalid-graph-name")),
            None => {
                if let Some(fresh) = shadows.get(&v.0) {
                    return GraphName::Variable(Variable(fresh.clone()));
                }
                gn.clone()
            }
        },
        _ => gn.clone(),
    }
}

/// 表达式代入（遮蔽名 → 新名；行内绑定 → 常量项；EXISTS/NotExists 递归代入——
/// 遮蔽表流入内嵌模式：同组 BIND 遮蔽的变量在嵌套组内按新名接续，由嵌套
/// exists_match 的二次代入（当前求值行）解析到具体值）
fn substitute_expr(
    e: &Expr,
    row: &Bindings,
    shadows: &HashMap<String, String>,
    penetrate_subqueries: bool,
) -> Expr {
    match e {
        Expr::Variable(v) => {
            if let Some(fresh) = shadows.get(&v.0) {
                return Expr::Variable(Variable(fresh.clone()));
            }
            match row.get(&v.0) {
                Some(t) => Expr::Term(t.clone()),
                None => Expr::Variable(v.clone()),
            }
        }
        Expr::Term(t) => Expr::Term(t.clone()),
        Expr::And(a, b) => Expr::And(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Or(a, b) => Expr::Or(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Not(a) => Expr::Not(Box::new(substitute_expr(
            a,
            row,
            shadows,
            penetrate_subqueries,
        ))),
        Expr::Eq(a, b) => Expr::Eq(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Ne(a, b) => Expr::Ne(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Lt(a, b) => Expr::Lt(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Le(a, b) => Expr::Le(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Gt(a, b) => Expr::Gt(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Ge(a, b) => Expr::Ge(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Add(a, b) => Expr::Add(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Sub(a, b) => Expr::Sub(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Mul(a, b) => Expr::Mul(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::Div(a, b) => Expr::Div(
            Box::new(substitute_expr(a, row, shadows, penetrate_subqueries)),
            Box::new(substitute_expr(b, row, shadows, penetrate_subqueries)),
        ),
        Expr::FunctionCall { iri, args } => {
            // 批 N T4（Debt #14，SHACL pre-binding 语义）：`BOUND($v)` 且 v 为
            // 代入变量 → 常量 true（pre-binding 下该变量恒绑定——代入把变量抹成
            // 常量后 BOUND(常量) 会值类型错误致 FILTER 静默 false，pre-binding-003/
            // 005 实证）
            if iri.0 == "BOUND"
                && matches!(args.first(), Some(Expr::Variable(v)) if row.contains_key(&v.0) && !shadows.contains_key(&v.0))
            {
                return Expr::Term(Term::Literal(Literal {
                    lexical: "true".into(),
                    datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
                    lang: None,

                    dir: None,
                }));
            }
            Expr::FunctionCall {
                iri: iri.clone(),
                args: args
                    .iter()
                    .map(|a| substitute_expr(a, row, shadows, penetrate_subqueries))
                    .collect(),
            }
        }
        // 嵌套 EXISTS/NotExists：外层代入一并下沉（嵌套求值行内已无外层变量，
        // 二次代入自然无操作；遮蔽表流入保证同组 BIND 遮蔽的变量不泄漏外层值）
        Expr::Exists(p) => Expr::Exists(Box::new(substitute_pat(
            p,
            row,
            shadows,
            penetrate_subqueries,
        ))),
        Expr::NotExists(p) => Expr::NotExists(Box::new(substitute_pat(
            p,
            row,
            shadows,
            penetrate_subqueries,
        ))),
    }
}

/// 项比较：双数值按数值序（批 Q2 / ADR-Q2-2：{Int,Big,Dec} 跨族精确比较——
/// scale 对齐 BigInt；涉 Float 降 f64；ill-typed 数值字面量（"NaN"^^xsd:integer
/// 等词法非法）→ None 不可比 = 类型错误，Debt #64 词法校验轮）；双 xsd:dateTime
/// 按瞬时值序（批 Q2 / ADR-Q2-3，Debt #6——ill-typed dateTime → None 类型错误）；
/// 否则 Term 派生字典序
pub(crate) fn cmp_terms(a: &Term, b: &Term) -> Option<std::cmp::Ordering> {
    match (probe_num(a), probe_num(b)) {
        (NumProbe::Num(x), NumProbe::Num(y)) => cmp_num(&x, &y),
        (NumProbe::IllTyped, _) | (_, NumProbe::IllTyped) => None,
        _ => match (datetime_micros(a), datetime_micros(b)) {
            (Some(x), Some(y)) => x.zip(y).map(|(u, v)| u.cmp(&v)),
            (None, None) => Some(canonical_term_for_key(a).cmp(&canonical_term_for_key(b))),
            // 单侧 dateTime vs 非 dateTime：派生字典序现状保持（值空间残余面）
            _ => Some(canonical_term_for_key(a).cmp(&canonical_term_for_key(b))),
        },
    }
}

/// xsd:dateTime 字面量 → 瞬时值微秒：Some(Some(v)) 可解析 / Some(None) ill-typed
/// 词法 / None 非 dateTime literal。无 tz 按 UTC（ADR-Q2-3 钉档披露）
pub(crate) fn datetime_micros(t: &Term) -> Option<Option<i64>> {
    let Term::Literal(l) = t else { return None };
    if l.datatype.as_ref().map(|d| d.0.as_str()) != Some(XSD_DATETIME) {
        return None;
    }
    Some(DateTime::parse(l.lexical.trim()).map(|d| d.to_epoch_micros()))
}

/// 数值序：涉 double/float 族 → f64 partial_cmp（NaN → None 不可比）；
/// 精确族 {Int,Big,Dec} → 塔内精确比较
pub(crate) fn cmp_num(x: &Num, y: &Num) -> Option<std::cmp::Ordering> {
    if x.family == NumFamily::Dbl || y.family == NumFamily::Dbl {
        x.value.as_f64().partial_cmp(&y.value.as_f64())
    } else {
        Some(exact_of(&x.value).cmp_exact(&exact_of(&y.value)))
    }
}

/// `=`/`!=` 相等判定（批 Q1b T3，ADR-Q1b-4，op-2 锚）：双 Triple → 成员递归
/// **值等**（literal 员数值跨家族值等——123 ≡ 123.0 ≡ 123e0，cmp_terms 双数值
/// 口径的 Equal 判定；IRI/bnode 员项等；嵌套 triple 递归）；双 literal 数值
/// 值等（批 Q2：{Int,Big,Dec} 跨族精确）；双 xsd:dateTime 可解析 → 瞬时值等
/// （批 Q2 / ADR-Q2-3，Debt #6——ill-typed 侧 bool 通道无三态，保持派生项等
/// 回落 = RDFterm-equal 现状钉档）；其余保持派生项等逐字（ill-typed 字面量
/// 项等 = RDFterm-equal 语义，词法+datatype 同一才等）
pub(crate) fn term_value_eq(a: &Term, b: &Term) -> bool {
    match (a, b) {
        (Term::Triple(x), Term::Triple(y)) => {
            term_value_eq(x.s(), y.s()) && x.p.0 == y.p.0 && term_value_eq(x.o(), y.o())
        }
        (Term::Literal(_), Term::Literal(_)) => match (probe_num(a), probe_num(b)) {
            (NumProbe::Num(x), NumProbe::Num(y)) => {
                cmp_num(&x, &y) == Some(std::cmp::Ordering::Equal)
            }
            _ => match (datetime_micros(a), datetime_micros(b)) {
                (Some(Some(x)), Some(Some(y))) => x == y,
                _ => term_same_term(a, b),
            },
        },
        _ => term_same_term(a, b),
    }
}

/// SPARQL ORDER BY 规范序（§15.1 + RDF 1.2 triple 扩展，批 Q1b T3，ADR-Q1b-4，
/// order-1/order-2 锚）：类秩 unbound < bnode < IRI < literal < triple（Term 派生
/// Ord 变体序为 Nn<Bn<Lit<Triple——iri<bnode 违规范，此处按秩修正）；同类内
/// bnode 标签/IRI 字符串字典序，literal 走 cmp_terms（数值跨家族值序）；triple
/// 成员递归 s→p→o 同法。
pub(crate) fn sparql_order_cmp(a: &Option<Term>, b: &Option<Term>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => sparql_term_cmp(x, y),
    }
}

pub(crate) fn sparql_term_cmp(a: &Term, b: &Term) -> std::cmp::Ordering {
    let rank = |t: &Term| match t {
        Term::BlankNode(_) => 0u8,
        Term::NamedNode(_) => 1,
        Term::Literal(_) => 2,
        Term::Triple(_) => 3,
    };
    let (ra, rb) = (rank(a), rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Term::Triple(x), Term::Triple(y)) => sparql_term_cmp(x.s(), y.s())
            .then_with(|| x.p.0.cmp(&y.p.0))
            .then_with(|| sparql_term_cmp(x.o(), y.o())),
        _ => cmp_terms(a, b).unwrap_or(std::cmp::Ordering::Equal),
    }
}

/// 数值家族（SPARQL 数值提升塔：integer < decimal < double）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NumFamily {
    Int,
    Dec,
    Dbl,
}

/// 数值承载（批 Q2 / ADR-Q2-2，Debt #64 清偿）：四层塔——
/// Int(i128) 快层 → Big(BigInt) 无界整数（>i128 词法/运算溢出透明晋升，
/// 批 M 的 f64 回退通道废止）→ Dec(Decimal) 精确定点（decimal 族恒精确，
/// f64 回落废止）→ Float(f64)（double/float 族语义保持）。
/// 不变量：family Int ⇒ value ∈ {Int,Big}；family Dec ⇒ value Dec；
/// family Dbl ⇒ value Float。
#[derive(Debug, Clone)]
pub(crate) enum NumValue {
    Int(i128),
    Big(BigInt),
    Dec(Decimal),
    Float(f64),
}

impl NumValue {
    /// f64 取用（浮点通路/混合运算——Big/Dec 超 f64 精确位时近似，钉档披露）
    pub(crate) fn as_f64(&self) -> f64 {
        match self {
            NumValue::Int(i) => *i as f64,
            NumValue::Big(b) => b.to_string().parse().unwrap_or(f64::NAN),
            NumValue::Dec(d) => d.as_f64(),
            NumValue::Float(v) => *v,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Num {
    pub(crate) value: NumValue,
    pub(crate) family: NumFamily,
}

/// 数值探测三态（批 Q2 词法校验轮，Debt #64「同批评估收口」）：
/// Num = 合法数值；IllTyped = 数值 datatype 但词法非法（算术 → 类型错误，
/// 比较 → 不可比错误，项等 → 回落 RDFterm 项等）；NotNumeric = 非数值 datatype
pub(crate) enum NumProbe {
    Num(Num),
    IllTyped,
    NotNumeric,
}

/// 字面量 → 数值探测（按 datatype 定家族 + 词法空间校验）。
/// 批 J T1：无 datatype 的 plain literal 不再按数值处理（SPARQL §17.3 运算符仅
/// 作用于数值字面量；plus-1/2-corrected 锚）；批 Q2：ill-typed 词法不再静默
/// 数值化（旧："NaN"^^xsd:integer → f64 NaN 参与运算——毒数据注入面废止）
pub(crate) fn probe_num(t: &Term) -> NumProbe {
    let Term::Literal(l) = t else {
        return NumProbe::NotNumeric;
    };
    let lex = l.lexical.trim();
    match l.datatype.as_ref().map(|d| d.0.as_str()) {
        Some(XSD_INTEGER) => {
            if !is_integer_lexical(lex) {
                return NumProbe::IllTyped;
            }
            let v = match lex.parse::<i128>() {
                Ok(i) => NumValue::Int(i),
                // >i128 → BigInt 无界层（词法已过校验，parse 恒成功）
                Err(_) => NumValue::Big(lex.parse::<BigInt>().expect("integer grammar checked")),
            };
            NumProbe::Num(Num {
                value: v,
                family: NumFamily::Int,
            })
        }
        Some(XSD_DECIMAL) => match Decimal::parse(lex) {
            Some(d) => NumProbe::Num(Num {
                value: NumValue::Dec(d),
                family: NumFamily::Dec,
            }),
            None => NumProbe::IllTyped,
        },
        Some(XSD_DOUBLE) | Some(XSD_FLOAT) => match lex.parse::<f64>() {
            Ok(v) => NumProbe::Num(Num {
                value: NumValue::Float(v),
                family: NumFamily::Dbl,
            }),
            Err(_) => NumProbe::IllTyped,
        },
        _ => NumProbe::NotNumeric,
    }
}

/// 字面量 → 数值（IllTyped/NotNumeric 均 None——调用侧按「非数值」语义处置：
/// 算术 error、聚合跳过/整体错误）
pub(crate) fn term_as_num(t: &Term) -> Option<Num> {
    match probe_num(t) {
        NumProbe::Num(n) => Some(n),
        _ => None,
    }
}

/// 精确族视图（{Int,Big} → I；Dec → D）：塔内算术/比较的统一操作数
#[derive(Debug, Clone)]
pub(crate) enum Exact {
    I(BigInt),
    D(Decimal),
}

pub(crate) fn exact_of(v: &NumValue) -> Exact {
    match v {
        NumValue::Int(i) => Exact::I(BigInt::from(*i)),
        NumValue::Big(b) => Exact::I(b.clone()),
        NumValue::Dec(d) => Exact::D(d.clone()),
        NumValue::Float(_) => unreachable!("exact_of: Float 不在精确族"),
    }
}

impl Exact {
    pub(crate) fn to_dec(&self) -> Decimal {
        match self {
            Exact::I(i) => Decimal::from_bigint(i.clone()),
            Exact::D(d) => d.clone(),
        }
    }

    pub(crate) fn cmp_exact(&self, o: &Exact) -> std::cmp::Ordering {
        match (self, o) {
            (Exact::I(a), Exact::I(b)) => a.cmp(b),
            _ => {
                let (a, b) = (self.to_dec(), o.to_dec());
                a.cmp_dec(&b)
            }
        }
    }

    pub(crate) fn add(self, o: Exact) -> Exact {
        match (self, o) {
            (Exact::I(a), Exact::I(b)) => Exact::I(a + b),
            (a, b) => Exact::D(a.to_dec().add(&b.to_dec())),
        }
    }

    pub(crate) fn sub(self, o: Exact) -> Exact {
        match (self, o) {
            (Exact::I(a), Exact::I(b)) => Exact::I(a - b),
            (a, b) => Exact::D(a.to_dec().sub(&b.to_dec())),
        }
    }

    pub(crate) fn mul(self, o: Exact) -> Exact {
        match (self, o) {
            (Exact::I(a), Exact::I(b)) => Exact::I(a * b),
            (a, b) => Exact::D(a.to_dec().mul(&b.to_dec())),
        }
    }

    pub(crate) fn div(self, o: Exact) -> Option<Exact> {
        let (a, b) = (self.to_dec(), o.to_dec());
        a.div(&b).map(Exact::D)
    }
}

/// 精确族结果 → Term：I → xsd:integer 词法直出（i128/Big 同 digits 形态）；
/// D → xsd:decimal 规范词法（fmt_decimal 形态：整数值补 ".0"）
pub(crate) fn exact_term(v: Exact, family: NumFamily) -> Term {
    match (v, family) {
        (Exact::I(i), NumFamily::Int) => integer_term(i),
        (Exact::I(i), _) => dec_term(&Decimal::from_bigint(i)),
        (Exact::D(d), _) => dec_term(&d),
    }
}

fn integer_term(v: BigInt) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,

        dir: None,
    })
}

fn dec_term(d: &Decimal) -> Term {
    Term::Literal(Literal {
        lexical: d.to_lexical(),
        datatype: Some(NamedNode::new(XSD_DECIMAL)),
        lang: None,

        dir: None,
    })
}

/// 函数结果口径 decimal 输出（fmt_num 形态：整数值不带小数点）
fn dec_term_fn(d: &Decimal) -> Term {
    Term::Literal(Literal {
        lexical: d.to_lexical_fn(),
        datatype: Some(NamedNode::new(XSD_DECIMAL)),
        lang: None,

        dir: None,
    })
}

/// 数值结果项（Float 通道）：按家族输出（Int 原样整数；Dec 定点词法；Dbl 科学计数词法）
pub(crate) fn num_term(value: f64, family: NumFamily) -> Term {
    let (lexical, dt) = match family {
        NumFamily::Int => ((value.trunc() as i64).to_string(), XSD_INTEGER),
        NumFamily::Dec => (fmt_decimal(value), XSD_DECIMAL),
        NumFamily::Dbl => (fmt_double(value), XSD_DOUBLE),
    };
    Term::Literal(Literal {
        lexical,
        datatype: Some(NamedNode::new(dt)),
        lang: None,

        dir: None,
    })
}

/// 数学函数结果（ABS/CEIL/FLOOR/ROUND/RAND）：家族保留，词法按 fmt_num
/// （积分量 → 整数字符串，spq_j_num_abs_ceil_floor_round 断言口径）
fn num_term_fn(value: f64, family: NumFamily) -> Term {
    let (lexical, dt) = match family {
        NumFamily::Int => ((value.trunc() as i64).to_string(), XSD_INTEGER),
        NumFamily::Dec => (fmt_num(value), XSD_DECIMAL),
        NumFamily::Dbl => (fmt_num(value), XSD_DOUBLE),
    };
    Term::Literal(Literal {
        lexical,
        datatype: Some(NamedNode::new(dt)),
        lang: None,

        dir: None,
    })
}

/// xsd:decimal 词法（v1 简化：f64 最短表示；整数值补 ".0"；Rust Display 不产指数形式）
fn fmt_decimal(v: f64) -> String {
    let s = v.to_string();
    if s.contains('.') {
        s
    } else {
        format!("{s}.0")
    }
}

/// xsd:double 词法（科学计数：尾数补足小数位、指数去 `+`——对齐 XSLT 规范形式）
fn fmt_double(v: f64) -> String {
    let s = format!("{v:e}"); // 形如 "3.21e4" / "2e-1"
    let (mantissa, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
    let mantissa = if mantissa.contains('.') {
        mantissa.to_string()
    } else {
        format!("{mantissa}.0")
    };
    format!("{mantissa}E{exp}")
}

/// 布尔字面量（xsd:boolean 标注：与查询解析产出的布尔字面量项相等判定一致）
pub(crate) fn bool_term(b: bool) -> Term {
    Term::Literal(Literal {
        lexical: if b { "true".into() } else { "false".into() },
        datatype: Some(NamedNode::new(XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}

/// xsd:integer 字面量 i128 精确通路（批 M，Debt #60：>i64 词法直出）
pub(crate) fn int_literal_i128(n: i128) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,

        dir: None,
    })
}

/// xsd:integer 字面量（函数/聚合整数结果统一标注）
pub(crate) fn int_literal(n: i64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,

        dir: None,
    })
}

/// 字符串字面量（plain / lang 保留；datatype 恒 None——RDF 1.1 simple literal）
/// triple term 规范词法（批 Q1）：`<<( s p o )>>` 递归——STR() 与错误面共用
fn triple_canonical(tt: &rena_rdf::triple_term::TripleTerm) -> String {
    use std::fmt::Write;
    let mut out = String::from("<<( ");
    let term_str = |t: &Term| match t {
        Term::NamedNode(n) => format!("<{}>", n.0),
        Term::BlankNode(b) => b.clone(),
        Term::Literal(l) => format!("{:?}", l.lexical),
        Term::Triple(inner) => triple_canonical(inner),
    };
    let _ = write!(
        out,
        "{} <{}> {} )>>",
        term_str(tt.s()),
        tt.p.0,
        term_str(tt.o())
    );
    out
}

/// dir 形态字符串字面量构造（批 P / ADR-P1）：CONCAT dir 保留与 STRLANGDIR 共用
fn str_lit_dir(lex: String, lang: Option<&str>, dir: Option<rena_rdf::term::BaseDir>) -> Term {
    debug_assert!(dir.is_none() || lang.is_some(), "dir 置位须伴 lang");
    Term::Literal(Literal {
        lexical: lex,
        datatype: None,
        lang: lang.map(String::from),
        dir,
    })
}

fn str_lit(lex: String, lang: Option<&str>) -> Term {
    Term::Literal(Literal {
        lexical: lex,
        datatype: None,
        lang: lang.map(String::from),

        dir: None,
    })
}

/// EBV（SPARQL 1.1 §17.2.2 全规则；批 J T1 评审修复 B-M-4——
/// 旧口径「lexical != "false" 即真」使 IF(0,1,2)=1、IF('0'^^xsd:boolean,1,2)=1 双红）：
/// - xsd:boolean 按值（"true"/"1" → true；"false"/"0" → false；非法词法 → 错误）；
/// - 数值（integer/decimal/double/float）按非零且非 NaN；
/// - 字符串（plain / lang / xsd:string）按词法非空；
/// - 其余类型（IRI/bnode/其他 typed）→ 类型错误。
///
/// 返回 Result：类型错误由调用点按各自语义处置（FILTER→false、IF→整体错误）。
pub(crate) fn ebv(t: &Term) -> Result<bool, ExprError> {
    let Term::Literal(l) = t else {
        return Err(value_err("EBV requires a literal"));
    };
    match l.datatype.as_ref().map(|d| d.0.as_str()) {
        Some(XSD_BOOLEAN) => match l.lexical.trim() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(value_err("invalid boolean lexical for EBV")),
        },
        Some(XSD_INTEGER) | Some(XSD_DECIMAL) | Some(XSD_DOUBLE) | Some(XSD_FLOAT) => {
            // 批 Q2 词法校验轮：ill-typed 数值词法 → 类型错误（旧 f64 parse
            // 静默面废止——"NaN"^^xsd:integer 旧产 false/true 混杂）；Float 臂
            // NaN → false / 非零 → true 口径逐字保持
            match probe_num(t) {
                NumProbe::Num(n) => match &n.value {
                    NumValue::Int(i) => Ok(*i != 0),
                    NumValue::Big(b) => Ok(!b.is_zero()),
                    NumValue::Dec(d) => Ok(!d.is_zero()),
                    NumValue::Float(v) => Ok(*v != 0.0 && !v.is_nan()),
                },
                NumProbe::IllTyped => Err(value_err("invalid numeric lexical for EBV")),
                NumProbe::NotNumeric => unreachable!("datatype 已匹配数值族"),
            }
        }
        // plain / xsd:string：按词法非空（§17.2.2 字符串规则）；
        // lang 字面量（datatype None 但 lang Some）→ 类型错误——§17.2.2 仅
        // plain literal（无 datatype 无 lang）与 xsd:string 走字符串规则，
        // 其余项含语言标签字面量均类型错误（批 J T5 评审 M-2，not-not 锚：
        // `!!?v` 对 "a"@en 行 ebv 须 unbound——修复前按词法非空误判 true）
        Some(XSD_STRING) => Ok(!l.lexical.is_empty()),
        None if l.lang.is_none() => Ok(!l.lexical.is_empty()),
        None => Err(value_err("EBV type error (language-tagged literal)")),
        // 其余 typed 字面量（dateTime 等）→ 类型错误
        Some(_) => Err(value_err("EBV type error")),
    }
}

/// ORDER BY 排序键：值类型错误 → None（排前，与既有 Option 语义一致）；
/// UnknownFunction 查询级错误传播
fn order_key<G: Graph>(
    e: &Expr,
    row: &Bindings,
    ctx: &ExecCtx<'_, G>,
) -> Result<Option<Term>, ExprError> {
    match eval_expr(e, row, ctx) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(None),
    }
}

/// 数值四则（Add/Sub/Mul）操作标记（批 Q2 签名重构：f64/i128 双闭包 → 塔内分派）
#[derive(Debug, Clone, Copy)]
enum ArithOp {
    Add,
    Sub,
    Mul,
}

/// 数值四则（批 Q2 / ADR-Q2-2）：精确族 {Int,Big,Dec} 全程精确（整数族 BigInt
/// 无界——批 M 的 i128 溢出 None 与批 L 前 f64 饱和通路同时废止；decimal 族
/// 定点精确）；任一侧 double/float 族 → f64 通道（SPARQL 数值提升塔）。
/// ill-typed/非数值 → None → 调用侧 arithmetic error（unbound）
fn arith_num(a: Term, b: Term, op: ArithOp) -> Option<Term> {
    let (na, nb) = (term_as_num(&a)?, term_as_num(&b)?);
    if na.family == NumFamily::Dbl || nb.family == NumFamily::Dbl {
        let (x, y) = (na.value.as_f64(), nb.value.as_f64());
        let r = match op {
            ArithOp::Add => x + y,
            ArithOp::Sub => x - y,
            ArithOp::Mul => x * y,
        };
        return Some(num_term(r, NumFamily::Dbl));
    }
    let (x, y) = (exact_of(&na.value), exact_of(&nb.value));
    let family = na.family.max(nb.family);
    let r = match op {
        ArithOp::Add => x.add(y),
        ArithOp::Sub => x.sub(y),
        ArithOp::Mul => x.mul(y),
    };
    Some(exact_term(r, family))
}

/// 两行兼容（共享变量取值一致）——LeftJoin 匹配判定（空交恒真：无共享变量的
/// 两行可合入，LeftJoin 的 disjoint 右支并入左行依赖此性质）
pub(crate) fn term_has_lang(t: &Term) -> bool {
    match t {
        Term::Literal(l) => l.lang.is_some(),
        Term::Triple(tt) => term_has_lang(tt.s()) || term_has_lang(tt.o()),
        _ => false,
    }
}

pub(crate) fn lang_opt_eq(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn pat_literal_eq(
    lex: &str,
    dt: &Option<NamedNode>,
    lang: &Option<String>,
    dir: Option<rena_rdf::term::BaseDir>,
    l: &Literal,
) -> bool {
    l.lexical == lex && &l.datatype == dt && lang_opt_eq(&l.lang, lang) && l.dir == dir
}

pub(crate) fn literal_same_term(a: &Literal, b: &Literal) -> bool {
    a.lexical == b.lexical
        && a.datatype == b.datatype
        && lang_opt_eq(&a.lang, &b.lang)
        && a.dir == b.dir
}

pub(crate) fn term_same_term(a: &Term, b: &Term) -> bool {
    match (a, b) {
        (Term::NamedNode(x), Term::NamedNode(y)) => x == y,
        (Term::BlankNode(x), Term::BlankNode(y)) => x == y,
        (Term::Literal(x), Term::Literal(y)) => literal_same_term(x, y),
        (Term::Triple(x), Term::Triple(y)) => {
            x.p == y.p && term_same_term(x.s(), y.s()) && term_same_term(x.o(), y.o())
        }
        _ => false,
    }
}

pub(crate) fn canonical_term_for_key(t: &Term) -> Term {
    match t {
        Term::Literal(l) => match &l.lang {
            Some(lang) if lang.bytes().any(|b| b.is_ascii_uppercase()) => Term::Literal(Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.clone(),
                lang: Some(lang.to_ascii_lowercase()),
                dir: l.dir,
            }),
            _ => t.clone(),
        },
        Term::Triple(tt) => {
            Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                canonical_term_for_key(tt.s()),
                tt.p.clone(),
                canonical_term_for_key(tt.o()),
            )))
        }
        _ => t.clone(),
    }
}

pub(crate) fn compatible(a: &Bindings, b: &Bindings) -> bool {
    for (k, v) in a {
        if let Some(v2) = b.get(k) {
            if !term_same_term(v, v2) {
                return false;
            }
        }
    }
    true
}

/// 批 T ADR-T7（Debt #51 清偿）：图变量在 MINUS 共享变量判定中的排除细化——
/// 仅当图变量**未**在 MINUS 两侧以数据变量身份（s/p/o 项位、表达式、Values 列、
/// 聚合/排序表达式）出现时，才从共享集合排除（批 J 原规则）；双侧均数据变量化时
/// 按普通变量参与 §18.5 判定（Jena 6.1.0 逐图语义下 ?g 经模式内容绑定即共享变量
/// ——probe F1 `GRAPH ?g { ?g :p :o MINUS { ?g :q :o } }` 对齐 {g1}）。
/// 图名位（IndexScan/PathScan.graph）与 BackfillGraphVar 图级绑定不计。
pub(crate) fn phys_op_has_data_var(op: &PhysicalOp, var: &str) -> bool {
    let mut stack: Vec<&PhysicalOp> = vec![op];
    while let Some(o) = stack.pop() {
        match o {
            PhysicalOp::KnnScan { .. } => {
                // 批 AD：knn 叶子按谓语路由不产生数据变量绑定（node/score 为
                // 输出变量，图语义由算子自含）——与 PathScan 叶判定同口径
                let _ = var;
            }
            PhysicalOp::KnnAnnScan { .. } => {
                // 批 AH：knn_ann 叶子同 KnnScan 口径——输出变量非数据变量绑定
                let _ = var;
            }
            PhysicalOp::PprScan { .. } => {
                // 批 AO：ppr 叶子同 KnnScan 口径——输出变量（?node/?rena_score）
                // 非数据变量绑定，图语义由算子自含
                let _ = var;
            }
            PhysicalOp::PprPipe { input, .. } => {
                stack.push(input);
            }
            PhysicalOp::ScoreScan { .. } => {
                // 批 AQ：score 叶子同 KnnScan 口径——输出变量非数据变量
                // 绑定（模型标识是参数非绑定），图语义由算子自含
                let _ = var;
            }
            PhysicalOp::BestCandidateScan { .. } => {
                // 批 BS：bestCandidate 叶子同 KnnScan 口径——输出变量
                // （?obj/?rena_score）非数据变量绑定，图语义由算子自含
                let _ = var;
            }
            PhysicalOp::ScorePipe { input, .. } => {
                // 批 AZ：候选流算子输出变量（node/?rena_score）同 ScoreScan
                // 口径不计——input 子树是真数据面，入栈递归
                stack.push(input);
            }
            PhysicalOp::IndexScan { pattern, .. } => {
                if triple_pat_has_data_var(pattern, var) {
                    return true;
                }
            }
            PhysicalOp::IndexRangeScan {
                pattern,
                constraints,
                residual,
                ..
            } => {
                if triple_pat_has_data_var(pattern, var)
                    || constraints.iter().any(|c| expr_has_var(&c.expr, var))
                    || residual.as_ref().is_some_and(|e| expr_has_var(e, var))
                {
                    return true;
                }
            }
            // 批 CE-A1：Leapfrog 环核原子任一含该数据变量即引用
            PhysicalOp::Leapfrog { atoms, .. } => {
                if atoms.iter().any(|a| triple_pat_has_data_var(a, var)) {
                    return true;
                }
            }
            PhysicalOp::PathScan {
                subject, object, ..
            } => {
                if term_pat_has_var(subject, var) || term_pat_has_var(object, var) {
                    return true;
                }
            }
            PhysicalOp::Values { vars, .. } => {
                if vars.iter().any(|v| v.0 == var) {
                    return true;
                }
            }
            PhysicalOp::Extend {
                input,
                var: v,
                expr,
                ..
            } => {
                if v.0 == var || expr_has_var(expr, var) {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::Filter { input, expr, .. } => {
                if expr_has_var(expr, var) {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::Join { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::Union(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            PhysicalOp::Minus { left, right, .. }
            | PhysicalOp::SemiJoin { left, right, .. }
            | PhysicalOp::AntiJoin { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::LeftJoin {
                left, right, expr, ..
            } => {
                if expr.as_ref().is_some_and(|e| expr_has_var(e, var)) {
                    return true;
                }
                stack.push(left);
                stack.push(right);
            }
            PhysicalOp::Project { input, .. }
            | PhysicalOp::Distinct(input)
            | PhysicalOp::Reduced(input)
            | PhysicalOp::Slice { input, .. } => stack.push(input),
            PhysicalOp::OrderBy { input, conditions } => {
                if conditions.iter().any(|(e, _)| expr_has_var(e, var)) {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::Group {
                input,
                group_vars,
                aggregations,
            } => {
                if group_vars.iter().any(|v| v.0 == var) {
                    return true;
                }
                if aggregations.iter().any(|(_, a)| agg_has_var(a, var)) {
                    return true;
                }
                stack.push(input);
            }
            PhysicalOp::Service { inner, .. } => stack.push(inner),
            PhysicalOp::ForEachGraph { inner, .. } => stack.push(inner),
            // 图变量回填为图级绑定（§18.2.2.6），不计数据变量
            PhysicalOp::BackfillGraphVar { input, .. } => stack.push(input),
            PhysicalOp::GraphNames { .. } | PhysicalOp::Empty => {}
        }
    }
    false
}

/// 三元组模式内数据变量出现判定（谓语位变量按批 H 占位编码 PathExpr::Iri("?v") 识别）
fn triple_pat_has_data_var(tp: &TriplePattern, var: &str) -> bool {
    term_pat_has_var(&tp.s, var)
        || term_pat_has_var(&tp.o, var)
        || match &tp.p {
            PredicatePat::Iri(_) => false,
            PredicatePat::Path(PathExpr::Iri(v)) => v.strip_prefix('?') == Some(var),
            PredicatePat::Path(_) => false, // 路径表达式内无变量（NPS/序列族均为 IRI 集）
        }
}

/// 项模式数据变量（TripleTerm 成员递归——嵌套深度 parser 预算 ≤8 封顶）
fn term_pat_has_var(tp: &TermPat, var: &str) -> bool {
    match tp {
        TermPat::Var(v) => v.as_str() == var,
        TermPat::TripleTerm(tt) => {
            term_pat_has_var(&tt.s, var)
                || term_pat_has_var(&tt.p, var)
                || term_pat_has_var(&tt.o, var)
        }
        _ => false,
    }
}

/// 表达式内变量出现判定（迭代栈；Exists/NotExists 内嵌图模式不作数据变量证据——
/// 保守向批 J W3C graph-minus 锚同向）
fn expr_has_var(e: &Expr, var: &str) -> bool {
    let mut stack = vec![e];
    while let Some(x) = stack.pop() {
        match x {
            Expr::Variable(v) => {
                if v.0 == var {
                    return true;
                }
            }
            Expr::Term(_) => {}
            Expr::Not(a) => stack.push(a),
            Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Eq(a, b)
            | Expr::Ne(a, b)
            | Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b) => {
                stack.push(a);
                stack.push(b);
            }
            Expr::FunctionCall { args, .. } => stack.extend(args),
            Expr::Exists(_) | Expr::NotExists(_) => {}
        }
    }
    false
}

/// 聚合表达式变量出现判定
fn agg_has_var(a: &AggExpr, var: &str) -> bool {
    match a {
        AggExpr::Count { expr, .. } => expr.as_ref().is_some_and(|e| expr_has_var(e, var)),
        AggExpr::Sum { expr, .. }
        | AggExpr::Min { expr, .. }
        | AggExpr::Max { expr, .. }
        | AggExpr::Avg { expr, .. } => expr_has_var(expr, var),
        AggExpr::GroupConcat { expr, .. } => expr_has_var(expr, var),
        AggExpr::Sample { expr, .. } => expr_has_var(expr, var),
    }
}

/// Minus 专用的兼容判定：SPARQL 1.1 §18.5——仅当兼容且共享变量非空时才移除左行。
/// （与 compatible 的空交恒真不同：无共享变量的两行不互相排除。）
/// 批 J T2（W3C graph-minus）：`exclude` 为 GRAPH ?g 的图变量名——图变量是 GRAPH
/// 算子级绑定（§18.2.2.6），扫描侧捷径把它绑入两侧行造成共享变量伪增，判定时
/// 按图上下文排除（execute_scan/execute_path 同根因，此处一处排除双侧同愈）。
fn minus_compatible(a: &Bindings, b: &Bindings, exclude: Option<&str>) -> bool {
    let shared = a
        .keys()
        .any(|k| Some(k.as_str()) != exclude && b.contains_key(k));
    shared && compatible(a, b)
}

/// 绑定行去重键：按键排序的 (变量名, Term) 序列（HashMap 自身无 Hash）
fn bindings_key(row: &Bindings) -> Vec<(String, Term)> {
    let mut key: Vec<(String, Term)> = row
        .iter()
        .map(|(k, v)| (k.clone(), canonical_term_for_key(v)))
        .collect();
    key.sort();
    key
}

/// Group 执行：按 group_vars 分组后逐组计算聚合。
/// 无 GROUP BY（group_vars 为空）时恒为单一隐式组——即便输入为空也产出一行
/// （SPARQL 1.1 §18.2.4.4：无分组键的聚合作用在全集上，空集 COUNT=0，
/// W3C agg-empty-group 套件覆盖）；有分组键时空输入 → 零组。
fn is_ground_triple_term_for_count(tt: &crate::ast::TripleTermPat) -> bool {
    let s_ok = match &tt.s {
        TermPat::Iri(_) => true,
        TermPat::TripleTerm(nested) => is_ground_triple_term_for_count(nested),
        TermPat::Var(_)
        | TermPat::Literal(_, _, _, _)
        | TermPat::Reified(_)
        | TermPat::BlankNode(_) => false,
    };
    if !s_ok || !matches!(tt.p, TermPat::Iri(_)) {
        return false;
    }
    match &tt.o {
        TermPat::Iri(_) => true,
        TermPat::Literal(_, _, lang, _) => lang.is_none(),
        TermPat::TripleTerm(nested) => is_ground_triple_term_for_count(nested),
        TermPat::Var(_) | TermPat::Reified(_) | TermPat::BlankNode(_) => false,
    }
}

fn term_pat_has_reified(tp: &TermPat) -> bool {
    match tp {
        TermPat::Reified(_) => true,
        TermPat::TripleTerm(tt) => {
            term_pat_has_reified(&tt.s)
                || term_pat_has_reified(&tt.p)
                || term_pat_has_reified(&tt.o)
        }
        _ => false,
    }
}

/// `#151`: 共享单谓词裸客体变量扫描准入（与数值排序白名单严格解耦），返回 `(pred_iri, target_var)`。
pub(crate) fn eligible_single_pred_object_scan(pat: &TriplePattern) -> Option<(&str, &str)> {
    let PredicatePat::Iri(pred_iri) = &pat.p else {
        return None;
    };
    let TermPat::Var(o_var) = &pat.o else {
        return None;
    };
    if term_pat_has_var(&pat.s, o_var) || term_pat_has_reified(&pat.s) {
        return None;
    }
    if matches!(&pat.s, TermPat::Literal(..)) {
        return None;
    }
    Some((pred_iri.as_str(), o_var.as_str()))
}

/// `#151`: 统一排序白名单判准（仅当谓词满足 `inline_order_whitelisted()` 且排序条件为单键裸 `Expr::Variable(o_var)` 时返回 `Some(asc)`）。
#[allow(dead_code)]
pub(crate) fn inline_order_whitelist(
    tags: rena_storage::PredObjectTagMask,
    conditions: &[(Expr, bool)],
    o_var: &str,
) -> Option<bool> {
    if !tags.inline_order_whitelisted() || conditions.len() != 1 {
        return None;
    }
    let (expr, asc) = &conditions[0];
    match expr {
        Expr::Variable(v) if v.0 == o_var => Some(*asc),
        _ => None,
    }
}

fn count_star_term_eligible<'a>(
    pat: &'a TermPat,
    is_subj: bool,
    vars: &mut HashSet<&'a str>,
    bnodes: &mut HashSet<&'a str>,
) -> bool {
    match pat {
        TermPat::Var(v) => vars.insert(v.as_str()),
        TermPat::Iri(_) => true,
        TermPat::Literal(_, _, lang, _) => !is_subj && lang.is_none(),
        TermPat::BlankNode(b) => bnodes.insert(b.as_str()),
        TermPat::TripleTerm(tt) => is_ground_triple_term_for_count(tt),
        TermPat::Reified(_) => false,
    }
}

/// Issue `#151` (`V6-M01`): 真实 `ast.rs` `TermPat` 7 行 `COUNT(*)` 准入矩阵（与数值排序
/// `inline_order_whitelist` 彻底解耦）：拒绝字面量主语、`@lang`、含变量/非 ground `TripleTerm`、
/// `Reified`、跨槽重复变量/空节点与复杂属性路径。
pub(crate) fn count_star_pattern_eligible(pat: &TriplePattern) -> bool {
    let mut vars: HashSet<&str> = HashSet::new();
    let mut bnodes: HashSet<&str> = HashSet::new();
    match &pat.p {
        PredicatePat::Iri(_) => {}
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => {
            vars.insert(&v[1..]);
        }
        PredicatePat::Path(_) => return false,
    }
    count_star_term_eligible(&pat.s, true, &mut vars, &mut bnodes)
        && count_star_term_eligible(&pat.o, false, &mut vars, &mut bnodes)
}

fn execute_group_tracked<G: Graph>(
    input: &PhysicalOp,
    group_vars: &[Variable],
    aggregations: &[(Variable, AggExpr)],
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    // 批 BL（ADR-BL1，COUNT 免物化）：Group{IndexScan} + 无分组 + 恰一 COUNT(*) → 计数快路径；
    // 形态或 TermPat 准入条件不满足时回落全量路径。
    if group_vars.is_empty() && aggregations.len() == 1 {
        if let PhysicalOp::IndexScan { pattern, graph } = input {
            if count_star_pattern_eligible(pattern) {
                let (out_var, agg) = &aggregations[0];
                if let crate::algebra::AggExpr::Count {
                    distinct: false,
                    expr: None,
                } = agg
                {
                    let n = count_scan(pattern, graph, ctx, depth)?;
                    let mut out: Bindings = HashMap::new();
                    out.insert(
                        out_var.0.clone(),
                        Term::Literal(rena_rdf::term::Literal {
                            lexical: n.to_string(),
                            datatype: Some(NamedNode::new(XSD_INTEGER)),
                            lang: None,
                            dir: None,
                        }),
                    );
                    return tracked_from_rows(vec![out]);
                }
            }
        }
    }
    if let Some(fast) = try_execute_group_inline_fast_tracked(input, group_vars, aggregations, ctx)?
    {
        return Ok(fast);
    }
    // Group 为减产算子（ADR-Q2-5 白名单外）：row_cap 阻断（None 下行）
    let in_tracked = execute_inner_tracked(input, ctx, depth, None)?;
    let TrackedRows { rows, mut mem } = in_tracked;
    let track = mem.has_lease();
    let in_covered = track && mem.total_accounted() > 0;
    type GroupKey = Vec<Option<Term>>;
    let mut groups_mem = MemoryScopeGuard::new();
    let mut groups: HashMap<GroupKey, (GroupKey, Vec<Bindings>)> = HashMap::new();
    for row in rows {
        ctx.tick_checkpoint()?;
        let row_bytes = if track {
            estimate_bindings_bytes(&row)
        } else {
            0
        };
        let key: Vec<Option<Term>> = group_vars
            .iter()
            .map(|v| row.get(&v.0).map(canonical_term_for_key))
            .collect();
        let entry = groups.entry(key);
        let is_new = matches!(entry, std::collections::hash_map::Entry::Vacant(_));
        if track {
            let delta = match (in_covered, is_new) {
                (true, true) => 128,
                (true, false) => 0,
                (false, true) => row_bytes.saturating_add(128),
                (false, false) => row_bytes,
            };
            groups_mem.charge(delta)?;
        }
        entry
            .or_insert_with(|| {
                (
                    group_vars.iter().map(|v| row.get(&v.0).cloned()).collect(),
                    Vec::new(),
                )
            })
            .1
            .push(row);
    }
    groups_mem.flush_pending()?;
    if group_vars.is_empty() && groups.is_empty() {
        groups.insert(Vec::new(), (Vec::new(), Vec::new()));
    }
    let mut extra_mem = MemoryScopeGuard::new();
    let mut freed_in = 0u64;
    let mut produced_out = 0u64;
    let mut out_groups = Vec::with_capacity(groups.len());
    for (_, (raw_key, group_rows)) in groups {
        let group_in_bytes = if track {
            estimate_rows_bytes(&group_rows)
        } else {
            0
        };
        let mut out: Bindings = HashMap::new();
        for (v, val) in group_vars.iter().zip(raw_key.iter()) {
            if let Some(t) = val {
                out.insert(v.0.clone(), t.clone());
            }
        }
        for (out_var, agg) in aggregations {
            if let Some(t) = eval_agg(agg, &group_rows, ctx)? {
                out.insert(out_var.0.clone(), t);
            }
        }
        drop(group_rows);
        if track {
            freed_in = freed_in.saturating_add(group_in_bytes);
            produced_out = produced_out.saturating_add(estimate_bindings_bytes(&out));
            let accounted = mem
                .total_accounted()
                .saturating_add(groups_mem.total_accounted())
                .saturating_add(extra_mem.total_accounted());
            let needed = mem
                .total_accounted()
                .saturating_sub(freed_in)
                .saturating_add(produced_out);
            if needed > accounted {
                extra_mem.charge(needed - accounted)?;
            }
        }
        out_groups.push(out);
    }
    drop(groups_mem);
    if track {
        mem.absorb(extra_mem)?;
        mem.adjust_to(produced_out)?;
    }
    Ok(TrackedRows::new(out_groups, mem))
}

/// 聚合求值（Count/Sum/Min/Max/Avg/GroupConcat/Sample；distinct 按求值后 Term 去重。
/// 数值提升 v1 最小塔：Sum/Avg 按最高家族（integer<decimal<double）求值，
/// Min/Max 数值序比较并保留原始项词法/datatype）。
/// 批 J T1：7 聚合语义零改动（git diff 验证），仅错误适配——值类型错误行跳过
/// （filter_map 现行为）；`UnknownFunction` 查询级错误传播（ADR-J1 聚合不回落）
pub(crate) fn empty_group_result(aggregations: &[(Variable, AggExpr)]) -> TrackedRows {
    let mut out: Bindings = HashMap::new();
    for (out_var, agg) in aggregations {
        match agg {
            AggExpr::Count { .. } | AggExpr::Sum { .. } => {
                out.insert(out_var.0.clone(), int_literal(0));
            }
            _ => {}
        }
    }
    TrackedRows::untracked(vec![out])
}

#[derive(Clone, Copy)]
enum FastAggKind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

fn classify_fast_group_aggs(
    aggregations: &[(Variable, AggExpr)],
    o_var: &str,
) -> Option<Vec<(String, FastAggKind)>> {
    if aggregations.is_empty() {
        return None;
    }
    let mut parsed = Vec::with_capacity(aggregations.len());
    for (out_var, agg) in aggregations {
        let kind = match agg {
            AggExpr::Count {
                distinct: false,
                expr: None,
            } => FastAggKind::Count,
            AggExpr::Count {
                distinct: false,
                expr: Some(e),
            } if matches!(e.as_ref(), Expr::Variable(v) if v.0 == o_var) => FastAggKind::Count,
            AggExpr::Sum {
                distinct: false,
                expr,
            } if matches!(expr.as_ref(), Expr::Variable(v) if v.0 == o_var) => FastAggKind::Sum,
            AggExpr::Avg {
                distinct: false,
                expr,
            } if matches!(expr.as_ref(), Expr::Variable(v) if v.0 == o_var) => FastAggKind::Avg,
            AggExpr::Min {
                distinct: false,
                expr,
            } if matches!(expr.as_ref(), Expr::Variable(v) if v.0 == o_var) => FastAggKind::Min,
            AggExpr::Max {
                distinct: false,
                expr,
            } if matches!(expr.as_ref(), Expr::Variable(v) if v.0 == o_var) => FastAggKind::Max,
            _ => return None,
        };
        parsed.push((out_var.0.clone(), kind));
    }
    Some(parsed)
}

pub(crate) fn try_execute_group_inline_fast_tracked<G: Graph>(
    input: &PhysicalOp,
    group_vars: &[Variable],
    aggregations: &[(Variable, AggExpr)],
    ctx: &ExecCtx<'_, G>,
) -> Result<Option<TrackedRows>, ExprError> {
    if !group_vars.is_empty() {
        return Ok(None);
    }
    let (pattern, graph, constraints, filter_graph) = match input {
        PhysicalOp::IndexScan { pattern, graph } => (pattern, graph, [].as_slice(), graph),
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            target_var: _,
            constraints,
            residual: None,
            filter_graph,
        } => (pattern, graph, constraints.as_slice(), filter_graph),
        _ => return Ok(None),
    };
    let Some((pred_iri, o_var)) = eligible_single_pred_object_scan(pattern) else {
        return Ok(None);
    };
    if !matches!(&pattern.s, TermPat::Var(sv) if sv != o_var) {
        return Ok(None);
    }
    let Some(parsed_aggs) = classify_fast_group_aggs(aggregations, o_var) else {
        return Ok(None);
    };
    if !ctx.graph.supports_inline_ordered_scalars() {
        return Ok(None);
    }
    let g_opt = match ctx.concrete_target_graph(graph) {
        ConcreteGraph::Single(g_opt) => g_opt,
        ConcreteGraph::Empty => {
            ctx.check_graph_error()?;
            return Ok(Some(empty_group_result(aggregations)));
        }
        ConcreteGraph::Complex => return Ok(None),
    };
    let (g_id, p_ord) = match ctx
        .graph
        .resolve_graph_pred_ids(g_opt, &NamedNode::new(pred_iri))
    {
        rena_storage::ResolvedGraphPred::Found(g_id, p_ord) => (g_id, p_ord),
        rena_storage::ResolvedGraphPred::NotFound => {
            ctx.check_graph_error()?;
            return Ok(Some(empty_group_result(aggregations)));
        }
        rena_storage::ResolvedGraphPred::Unsupported => return Ok(None),
    };
    let Some(tags) = ctx.graph.inspect_pred_object_tags(g_id, p_ord) else {
        ctx.check_graph_error()?;
        return Ok(None);
    };
    if tags.is_empty() {
        ctx.check_graph_error()?;
        return Ok(Some(empty_group_result(aggregations)));
    }
    let segments = crate::exec::range_pushdown::compile_constraints(constraints, tags);
    if segments.outer.is_empty() {
        ctx.check_graph_error()?;
        return Ok(Some(empty_group_result(aggregations)));
    }

    let need_count_sum_avg = parsed_aggs
        .iter()
        .any(|(_, k)| matches!(k, FastAggKind::Count | FastAggKind::Sum | FastAggKind::Avg));
    let need_min = parsed_aggs
        .iter()
        .any(|(_, k)| matches!(k, FastAggKind::Min));
    let need_max = parsed_aggs
        .iter()
        .any(|(_, k)| matches!(k, FastAggKind::Max));
    let need_minmax = need_min || need_max;
    if need_minmax && !tags.inline_order_whitelisted() {
        return Ok(None);
    }

    let all_outer_inner = segments.outer.iter().all(|&(lo, hi)| {
        segments
            .inner
            .iter()
            .any(|&(ilo, ihi)| ilo <= lo && hi <= ihi)
    });
    if !need_count_sum_avg && need_minmax && all_outer_inner {
        let mut out: Bindings = HashMap::new();
        let min_term = if need_min {
            let Some(mut s) = OrderedRangeStream::open(
                ctx.graph,
                g_id,
                p_ord,
                &segments.outer,
                tags,
                false,
                true,
            )?
            else {
                return Ok(None);
            };
            let first = s.next_pair()?;
            ctx.check_graph_error()?;
            match first {
                Some((_, o_id)) => {
                    ctx.tick_checkpoint()?;
                    ctx.row_checkpoint()?;
                    let Some(t) = ctx
                        .graph
                        .decode_term_id(o_id)
                        .map_err(ExprError::from_storage)?
                    else {
                        return Err(ExprError::Storage(format!(
                            "missing decoded object TermId {o_id:#x} in MIN fast path"
                        )));
                    };
                    Some(t)
                }
                None => None,
            }
        } else {
            None
        };
        let max_term = if need_max {
            let Some(mut s) = OrderedRangeStream::open(
                ctx.graph,
                g_id,
                p_ord,
                &segments.outer,
                tags,
                true,
                true,
            )?
            else {
                return Ok(None);
            };
            let first = s.next_pair()?;
            ctx.check_graph_error()?;
            match first {
                Some((_, o_id)) => {
                    ctx.tick_checkpoint()?;
                    ctx.row_checkpoint()?;
                    let Some(t) = ctx
                        .graph
                        .decode_term_id(o_id)
                        .map_err(ExprError::from_storage)?
                    else {
                        return Err(ExprError::Storage(format!(
                            "missing decoded object TermId {o_id:#x} in MAX fast path"
                        )));
                    };
                    Some(t)
                }
                None => None,
            }
        } else {
            None
        };
        for (name, kind) in &parsed_aggs {
            match kind {
                FastAggKind::Min => {
                    if let Some(ref t) = min_term {
                        out.insert(name.clone(), t.clone());
                    }
                }
                FastAggKind::Max => {
                    if let Some(ref t) = max_term {
                        out.insert(name.clone(), t.clone());
                    }
                }
                _ => unreachable!(),
            }
        }
        return tracked_from_rows(vec![out]).map(Some);
    }

    // 单遍 (o_id, s_id) 升序双通道累加器：与基准 values() 在同一 v7 视图上逐比特等价
    let Some(cursor) =
        ctx.graph
            .open_pred_object_range_cursor(g_id, p_ord, segments.outer.clone(), false)
    else {
        return Ok(None);
    };
    let fctx = ctx.with_active_graph(filter_graph);
    let mut count = 0u64;
    let mut int_sum_big = BigInt::zero();
    let mut dec_scaled_sum_big = BigInt::zero();
    let mut has_inline_dec = false;
    let mut has_dec = false;
    let mut dict_dec_sum: Option<crate::exec::numtower::Decimal> = None;
    let mut has_dbl = false;
    let mut f64_sum = 0.0_f64;
    let mut numeric_type_error = false;
    let is_mixed_int_dec = tags.has_int
        && tags.has_dec
        && !tags.has_bool
        && !tags.has_dbl
        && !tags.has_dt
        && !tags.has_dict;
    let mut first_other_or_int: Option<u64> = None;
    let mut last_other_or_int: Option<u64> = None;
    let mut first_dec: Option<u64> = None;
    let mut last_dec: Option<u64> = None;

    for item in cursor {
        ctx.tick_checkpoint()?;
        let (_s_id, o_id) = item.map_err(ExprError::from_storage)?;
        let decoded_opt = if !segments.is_in_inner(o_id) {
            let Some(o_term) = ctx
                .graph
                .decode_term_id(o_id)
                .map_err(ExprError::from_storage)?
            else {
                return Err(ExprError::Storage(format!(
                    "missing decoded object TermId {o_id:#x} in fast Group Shell"
                )));
            };
            let mut tmp_row: Bindings = HashMap::with_capacity(1);
            tmp_row.insert(o_var.to_string(), o_term);
            let mut ok = true;
            for c in constraints {
                if !eval_filter(&c.expr, &tmp_row, &fctx)? {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            tmp_row.remove(o_var)
        } else {
            None
        };
        ctx.row_checkpoint()?;
        count += 1;
        let tag = (o_id >> 60) as u8;
        match tag {
            rena_rdf::dict::INLINE_TAG_INTEGER => {
                if first_other_or_int.is_none() {
                    first_other_or_int = Some(o_id);
                }
                last_other_or_int = Some(o_id);
                if need_count_sum_avg && !numeric_type_error {
                    let v = rena_rdf::inline_term::decode_inline_i64(o_id).ok_or_else(|| {
                        ExprError::Storage(format!("invalid inline 0xB TermId {o_id:#x}"))
                    })?;
                    int_sum_big += BigInt::from(v);
                    f64_sum += v as f64;
                }
            }
            rena_rdf::dict::INLINE_TAG_DECIMAL => {
                if is_mixed_int_dec {
                    if first_dec.is_none() {
                        first_dec = Some(o_id);
                    }
                    last_dec = Some(o_id);
                } else {
                    if first_other_or_int.is_none() {
                        first_other_or_int = Some(o_id);
                    }
                    last_other_or_int = Some(o_id);
                }
                if need_count_sum_avg && !numeric_type_error {
                    let s = rena_rdf::inline_term::decode_inline_decimal_scaled(o_id).ok_or_else(
                        || ExprError::Storage(format!("invalid inline 0xC TermId {o_id:#x}")),
                    )?;
                    has_inline_dec = true;
                    has_dec = true;
                    dec_scaled_sum_big += BigInt::from(s);
                    f64_sum += rena_rdf::inline_term::inline_dec_as_f64_exact(s);
                }
            }
            rena_rdf::dict::INLINE_TAG_DOUBLE => {
                if first_other_or_int.is_none() {
                    first_other_or_int = Some(o_id);
                }
                last_other_or_int = Some(o_id);
                if need_count_sum_avg && !numeric_type_error {
                    let v = rena_rdf::inline_term::decode_inline_f64(o_id).map_err(|_| {
                        ExprError::Storage(format!("invalid inline 0xD TermId {o_id:#x}"))
                    })?;
                    has_dbl = true;
                    f64_sum += v;
                }
            }
            rena_rdf::dict::INLINE_TAG_BOOLEAN | rena_rdf::dict::INLINE_TAG_DATETIME => {
                if first_other_or_int.is_none() {
                    first_other_or_int = Some(o_id);
                }
                last_other_or_int = Some(o_id);
                numeric_type_error = true;
            }
            _ => {
                // 词典 TermId（0x0..=0x9 / 0xF）按实解码转数字（含 BigInt/高清 Decimal/Float）
                if parsed_aggs
                    .iter()
                    .any(|(_, k)| matches!(k, FastAggKind::Sum | FastAggKind::Avg))
                    && !numeric_type_error
                {
                    let o_term = match decoded_opt {
                        Some(t) => t,
                        None => ctx
                            .graph
                            .decode_term_id(o_id)
                            .map_err(ExprError::from_storage)?
                            .ok_or_else(|| {
                                ExprError::Storage(format!(
                                    "missing decoded dict TermId {o_id:#x} in fast Group"
                                ))
                            })?,
                    };
                    match term_as_num(&o_term) {
                        Some(n) => {
                            f64_sum += n.value.as_f64();
                            match n.family {
                                NumFamily::Int => {}
                                NumFamily::Dec => has_dec = true,
                                NumFamily::Dbl => has_dbl = true,
                            }
                            if !has_dbl {
                                match n.value {
                                    NumValue::Int(i) => int_sum_big += BigInt::from(i),
                                    NumValue::Big(b) => int_sum_big += b,
                                    NumValue::Dec(d) => {
                                        dict_dec_sum = Some(match dict_dec_sum.take() {
                                            Some(acc) => acc.add(&d),
                                            None => d,
                                        });
                                    }
                                    NumValue::Float(_) => has_dbl = true,
                                }
                            }
                        }
                        None => numeric_type_error = true,
                    }
                }
            }
        }
    }
    ctx.check_graph_error()?;

    let mut out: Bindings = HashMap::new();
    let exact_sum_fn = || -> Exact {
        let mut acc = Exact::I(int_sum_big.clone());
        if has_inline_dec {
            acc = acc.add(Exact::D(crate::exec::numtower::Decimal {
                mant: dec_scaled_sum_big.clone(),
                scale: 6,
            }));
        }
        if let Some(ref d) = dict_dec_sum {
            acc = acc.add(Exact::D(d.clone()));
        }
        acc
    };

    let min_o_id = if need_min {
        if is_mixed_int_dec {
            match (first_other_or_int, first_dec) {
                (Some(i_id), Some(d_id)) => {
                    let iv = (rena_rdf::inline_term::decode_inline_i64(i_id).ok_or_else(|| {
                        ExprError::Storage(format!("invalid inline 0xB id {i_id:#x}"))
                    })? as i128)
                        * 1_000_000;
                    let dv = rena_rdf::inline_term::decode_inline_decimal_scaled(d_id).ok_or_else(
                        || ExprError::Storage(format!("invalid inline 0xC id {d_id:#x}")),
                    )? as i128;
                    if iv <= dv {
                        Some(i_id)
                    } else {
                        Some(d_id)
                    }
                }
                (a, b) => a.or(b),
            }
        } else {
            first_other_or_int
        }
    } else {
        None
    };

    let max_o_id = if need_max {
        if is_mixed_int_dec {
            match (last_other_or_int, last_dec) {
                (Some(i_id), Some(d_id)) => {
                    let iv = (rena_rdf::inline_term::decode_inline_i64(i_id).ok_or_else(|| {
                        ExprError::Storage(format!("invalid inline 0xB id {i_id:#x}"))
                    })? as i128)
                        * 1_000_000;
                    let dv = rena_rdf::inline_term::decode_inline_decimal_scaled(d_id).ok_or_else(
                        || ExprError::Storage(format!("invalid inline 0xC id {d_id:#x}")),
                    )? as i128;
                    if dv >= iv {
                        Some(d_id)
                    } else {
                        Some(i_id)
                    }
                }
                (a, b) => a.or(b),
            }
        } else {
            last_other_or_int
        }
    } else {
        None
    };

    for (name, kind) in parsed_aggs {
        match kind {
            FastAggKind::Count => {
                out.insert(name, int_literal(count as i64));
            }
            FastAggKind::Sum => {
                if count == 0 {
                    out.insert(name, int_literal(0));
                } else if !numeric_type_error {
                    let term = if has_dbl {
                        num_term(f64_sum, NumFamily::Dbl)
                    } else {
                        let fam = if has_dec {
                            NumFamily::Dec
                        } else {
                            NumFamily::Int
                        };
                        exact_term(exact_sum_fn(), fam)
                    };
                    out.insert(name, term);
                }
            }
            FastAggKind::Avg => {
                if count > 0 && !numeric_type_error {
                    if has_dbl {
                        out.insert(name, num_term(f64_sum / (count as f64), NumFamily::Dbl));
                    } else if let Some(r) = exact_sum_fn().div(Exact::I(BigInt::from(count))) {
                        out.insert(name, exact_term(r, NumFamily::Dec));
                    }
                }
            }
            FastAggKind::Min => {
                if let Some(id) = min_o_id {
                    let t = ctx
                        .graph
                        .decode_term_id(id)
                        .map_err(ExprError::from_storage)?
                        .ok_or_else(|| ExprError::Storage(format!("missing MIN TermId {id:#x}")))?;
                    out.insert(name, t);
                }
            }
            FastAggKind::Max => {
                if let Some(id) = max_o_id {
                    let t = ctx
                        .graph
                        .decode_term_id(id)
                        .map_err(ExprError::from_storage)?
                        .ok_or_else(|| ExprError::Storage(format!("missing MAX TermId {id:#x}")))?;
                    out.insert(name, t);
                }
            }
        }
    }
    tracked_from_rows(vec![out]).map(Some)
}

pub(crate) fn eval_agg<G: Graph>(
    agg: &AggExpr,
    rows: &[Bindings],
    ctx: &ExecCtx<'_, G>,
) -> Result<Option<Term>, ExprError> {
    use crate::algebra::AggExpr as A;
    // 表达式在各行求值（值类型错误行不参与聚合；UnknownFunction 传播），
    // distinct 时去重
    fn values<G2: Graph>(
        expr: &Expr,
        rows: &[Bindings],
        distinct: bool,
        ctx: &ExecCtx<'_, G2>,
    ) -> Result<Vec<Term>, ExprError> {
        let mut vals: Vec<Term> = Vec::new();
        for r in rows {
            match eval_expr(expr, r, ctx) {
                Ok(t) => vals.push(t),
                Err(e) if e.is_static() => return Err(e),
                Err(_) => {}
            }
        }
        if distinct {
            vals.sort_by_key(canonical_term_for_key);
            vals.dedup_by(|a, b| term_same_term(a, b));
        }
        Ok(vals)
    }
    match agg {
        A::Count { distinct, expr } => {
            let n = match expr {
                Some(e) => values(e, rows, *distinct, ctx)?.len(),
                None => rows.len(), // COUNT(*)：全行计数（含求值失败行）
            };
            Ok(Some(int_literal(n as i64)))
        }
        A::Sum { distinct, expr } => {
            // 数值提升：全整数 → integer（批 Q2：BigInt 无界精确，旧 i128 溢出
            // 回退 f64 面收口）；decimal 族 → 定点精确；含 double → f64 通道。
            // 类型错误语义（W3C agg-err 套件）：求值成功的值中存在非数值项
            // （含 ill-typed 数值字面量）→ 聚合整体错误（None，变量不绑定）；
            // 求值失败的行本就不参与
            let vals = values(expr, rows, *distinct, ctx)?;
            let nums: Vec<Num> = vals.iter().filter_map(term_as_num).collect();
            if !vals.is_empty() && nums.len() != vals.len() {
                return Ok(None);
            }
            let family = nums
                .iter()
                .map(|n| n.family)
                .max()
                .unwrap_or(NumFamily::Int);
            if family == NumFamily::Dbl {
                let sum: f64 = nums.iter().map(|n| n.value.as_f64()).sum();
                return Ok(Some(num_term(sum, NumFamily::Dbl)));
            }
            let mut acc = Exact::I(BigInt::zero());
            for n in &nums {
                acc = acc.add(exact_of(&n.value));
            }
            Ok(Some(exact_term(acc, family)))
        }
        A::Min { distinct, expr } => {
            let vals = values(expr, rows, *distinct, ctx)?;
            Ok(vals
                .iter()
                .min_by(|a, b| cmp_terms(a, b).unwrap_or(std::cmp::Ordering::Equal))
                .cloned())
        }
        A::Max { distinct, expr } => {
            let vals = values(expr, rows, *distinct, ctx)?;
            Ok(vals
                .iter()
                .max_by(|a, b| cmp_terms(a, b).unwrap_or(std::cmp::Ordering::Equal))
                .cloned())
        }
        A::Avg { distinct, expr } => {
            // 类型错误语义同 Sum：非数值值存在 → 聚合错误（W3C agg-err 套件）
            let vals = values(expr, rows, *distinct, ctx)?;
            let nums: Vec<Num> = vals.iter().filter_map(term_as_num).collect();
            if nums.is_empty() || nums.len() != vals.len() {
                Ok(None)
            } else {
                // 均值：整数/decimal 序列均值按 decimal（SPARQL 运算符映射）；
                // 批 Q2：精确塔（sum/计数 Decimal 精确除法）；含 double → f64 通道
                if nums.iter().any(|n| n.family == NumFamily::Dbl) {
                    let avg =
                        nums.iter().map(|n| n.value.as_f64()).sum::<f64>() / nums.len() as f64;
                    Ok(Some(num_term(avg, NumFamily::Dbl)))
                } else {
                    let mut acc = Exact::I(BigInt::zero());
                    for n in &nums {
                        acc = acc.add(exact_of(&n.value));
                    }
                    match acc.div(Exact::I(BigInt::from(nums.len()))) {
                        Some(r) => Ok(Some(exact_term(r, NumFamily::Dec))),
                        None => Ok(None), // 除零不可达（len≥1），防御臂
                    }
                }
            }
        }
        A::GroupConcat {
            distinct,
            expr,
            separator,
        } => {
            let vals = values(expr, rows, *distinct, ctx)?;
            let sep = separator.clone().unwrap_or_else(|| " ".into());
            let joined = vals
                .iter()
                .map(|t| match t {
                    Term::Literal(l) => l.lexical.clone(),
                    Term::NamedNode(n) => n.0.clone(),
                    Term::BlankNode(b) => b.clone(),
                    Term::Triple(_) => String::new(), // v1：triple term 不拼接
                })
                .collect::<Vec<_>>()
                .join(&sep);
            Ok(Some(Term::Literal(Literal {
                lexical: joined,
                datatype: None,
                lang: None,

                dir: None,
            })))
        }
        A::Sample { distinct, expr } => Ok(values(expr, rows, *distinct, ctx)?.into_iter().next()),
    }
}

// ---------------------------------------------------------------------------
// 批 BA（ADR-BA3）：EXPLAIN 计划导出——PhysicalOp 树 JSON 序列化（静态子集）
// ---------------------------------------------------------------------------

/// JSON 字符串转义（结果集 results.rs 手写序列化同款纪律——零新依赖）
pub fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// PhysicalOp 树 JSON（委托至 `crate::exec::explain` 单源实现）。
pub fn op_to_json(op: &PhysicalOp) -> String {
    crate::exec::explain::op_to_json(op)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra::Expr as E;
    use rena_storage::{Dataset, MemoryDataset};

    fn nn(s: &str) -> NamedNode {
        NamedNode::new(s)
    }

    fn int_term(n: i64) -> Term {
        Term::Literal(Literal {
            lexical: n.to_string(),
            datatype: Some(nn(XSD_INTEGER)),
            lang: None,

            dir: None,
        })
    }

    // 覆盖:M-5 未知函数报错可观测红（physical.rs 模块内单测）——直接断言
    // eval_expr 对未知函数返回 Err(ExprError::UnknownFunction)（crate 内可见，
    // 红绿可执行）；对应集成侧 spq_j_eval_unknown_function_errors（SELECT 投影
    // 路径 → QueryError::Eval）与 spq_j_unknown_function_query_error（FILTER 路径）
    #[test]
    fn spq_j_eval_unknown_function_errors() {
        let ds = MemoryDataset::new(1);
        let g = ds.default_graph().unwrap();
        let exists_evals = std::sync::atomic::AtomicUsize::new(0);
        let rows_seen_cell = std::cell::Cell::new(0u64);
        let ctx = ExecCtx {
            graph: &g,
            named_graphs: &[],
            service_executor: None,
            union_default: false,
            now_lexical: String::new(),
            active_graph: GraphName::Default,
            active_default_graph: None,
            from_default: Vec::new(),
            from_named: Vec::new(),
            exists_evals: &exists_evals,
            rows_seen: &rows_seen_cell,
            max_exists_evals: MAX_EXISTS_EVALS,
            exec_deadline: WallInstant::now() + MAX_EXEC_WALLCLOCK,
            union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
            knn_ann_cache: std::rc::Rc::default(),
            custom_fn: None,
            embedding_index: None,
            score_registry: None,
            // 批 BB（ADR-BB3）：统计槽默认 None（测试构造点机械补行——批 AQ 先例）
            score_stats: None,
        };
        let e = E::FunctionCall {
            iri: nn("FOO"),
            args: vec![E::Term(int_term(1))],
        };
        let row: Bindings = HashMap::new();
        let err = eval_expr(&e, &row, &ctx).expect_err("未知函数应报 Err(UnknownFunction)");
        assert!(
            matches!(err, ExprError::UnknownFunction(_)),
            "未知函数应为 UnknownFunction 变体，实际 {err:?}"
        );
    }

    // 覆盖:I-3（T2 双审：exists_match 错误传播锁）——值类型错误在 eval_filter/
    // Extend/聚合按设计回落（无传播形态可构造），本锁以唯一可穿透 execute 的查询级
    // 静态性错误（UnknownFunction）直测 exists_match 的 `?` 传播路径不吞错（防变异：
    // unwrap_or(false) 类吞错改写即红）。查询级 precheck_unknown_functions 在
    // exec/mod.rs 先行拦截，此处直构图模式绕过预检，专测 exists_match 自身传播
    #[test]
    fn spq_j_exists_match_error_propagates() {
        let ds = MemoryDataset::new(1);
        let g = ds.default_graph().unwrap();
        let exists_evals = std::sync::atomic::AtomicUsize::new(0);
        let rows_seen_cell = std::cell::Cell::new(0u64);
        let ctx = ExecCtx {
            graph: &g,
            named_graphs: &[],
            service_executor: None,
            union_default: false,
            now_lexical: String::new(),
            active_graph: GraphName::Default,
            active_default_graph: None,
            from_default: Vec::new(),
            from_named: Vec::new(),
            exists_evals: &exists_evals,
            rows_seen: &rows_seen_cell,
            max_exists_evals: MAX_EXISTS_EVALS,
            exec_deadline: WallInstant::now() + MAX_EXEC_WALLCLOCK,
            union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
            knn_ann_cache: std::rc::Rc::default(),
            custom_fn: None,
            embedding_index: None,
            score_registry: None,
            // 批 BB（ADR-BB3）：统计槽默认 None（测试构造点机械补行——批 AQ 先例）
            score_stats: None,
        };
        // 内嵌模式：Filter{ 未知函数, Empty }——execute 内 eval_filter 对静态性错误
        // 不回落 → Err 穿透 execute → exists_match 须经 `?` 传播而非吞成 Ok
        let p = GraphPattern::Filter {
            expr: E::FunctionCall {
                iri: nn("FOO"),
                args: vec![E::Term(int_term(1))],
            },
            inner: Box::new(GraphPattern::Empty),
        };
        let row: Bindings = HashMap::new();
        let err = exists_match(&p, &row, &ctx).expect_err("exists_match 应传播 Err 不吞");
        assert!(
            matches!(err, ExprError::UnknownFunction(_)),
            "应为 UnknownFunction 变体，实际 {err:?}"
        );
        // 对照：值类型错误（除零）按设计回落 Ok（FILTER 语义行过滤）——exists_match
        // 层面无吞错（值类型错误本就不该穿透），锁定 ADR-J1 分层不漂移
        let p2 = GraphPattern::Filter {
            expr: E::Gt(
                Box::new(E::Div(
                    Box::new(E::Term(int_term(1))),
                    Box::new(E::Term(int_term(0))),
                )),
                Box::new(E::Term(int_term(0))),
            ),
            inner: Box::new(GraphPattern::Empty),
        };
        assert!(
            exists_match(&p2, &row, &ctx).is_ok(),
            "值类型错误按设计回落 Ok（行过滤），不得穿透 exists_match"
        );
    }

    // 覆盖:ADR-J1 值类型错误 ≠ 查询级错误（分层防漂移：除零为值类型错误）
    #[test]
    fn spq_j_div_by_zero_is_value_error() {
        let ds = MemoryDataset::new(1);
        let g = ds.default_graph().unwrap();
        let exists_evals = std::sync::atomic::AtomicUsize::new(0);
        let rows_seen_cell = std::cell::Cell::new(0u64);
        let ctx = ExecCtx {
            graph: &g,
            named_graphs: &[],
            service_executor: None,
            union_default: false,
            now_lexical: String::new(),
            active_graph: GraphName::Default,
            active_default_graph: None,
            from_default: Vec::new(),
            from_named: Vec::new(),
            exists_evals: &exists_evals,
            rows_seen: &rows_seen_cell,
            max_exists_evals: MAX_EXISTS_EVALS,
            exec_deadline: WallInstant::now() + MAX_EXEC_WALLCLOCK,
            union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
            knn_ann_cache: std::rc::Rc::default(),
            custom_fn: None,
            embedding_index: None,
            score_registry: None,
            // 批 BB（ADR-BB3）：统计槽默认 None（测试构造点机械补行——批 AQ 先例）
            score_stats: None,
        };
        let e = E::Div(
            Box::new(E::Term(int_term(1))),
            Box::new(E::Term(int_term(0))),
        );
        let row: Bindings = HashMap::new();
        let err = eval_expr(&e, &row, &ctx).expect_err("除零应为值类型错误");
        assert!(
            matches!(err, ExprError::Value(_)),
            "除零应为 Value 变体，实际 {err:?}"
        );
        assert!(!err.is_static(), "除零非查询级静态性错误");
    }

    // 覆盖:批 J T1 评审修复 B-M-6（ABS 溢出分支）+ 批 M 回刷：i128 通路下
    // i64::MIN 可精确表达（旧注释「不可经查询文本表达（脱糖 `0 - n` 饱和）」
    // 随批 M 失效——spq_m_i64_min_expressible_exact 查询文本锚）；ABS(i64::MIN)
    // 精确 + ABS(i128::MIN) 批 Q2 无界塔 BigInt 晋升精确（旧溢出错误面退役）
    // + ROUND 恒等路径同口
    #[test]
    fn spq_j_abs_i64_min_overflow() {
        let ds = MemoryDataset::new(1);
        let g = ds.default_graph().unwrap();
        let exists_evals = std::sync::atomic::AtomicUsize::new(0);
        let rows_seen_cell = std::cell::Cell::new(0u64);
        let ctx = ExecCtx {
            graph: &g,
            named_graphs: &[],
            service_executor: None,
            union_default: false,
            now_lexical: String::new(),
            active_graph: GraphName::Default,
            active_default_graph: None,
            from_default: Vec::new(),
            from_named: Vec::new(),
            exists_evals: &exists_evals,
            rows_seen: &rows_seen_cell,
            max_exists_evals: MAX_EXISTS_EVALS,
            exec_deadline: WallInstant::now() + MAX_EXEC_WALLCLOCK,
            union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
            knn_ann_cache: std::rc::Rc::default(),
            custom_fn: None,
            embedding_index: None,
            score_registry: None,
            // 批 BB（ADR-BB3）：统计槽默认 None（测试构造点机械补行——批 AQ 先例）
            score_stats: None,
        };
        let min_term = Term::Literal(Literal {
            lexical: "-9223372036854775808".into(),
            datatype: Some(nn(XSD_INTEGER)),
            lang: None,

            dir: None,
        });
        let row: Bindings = HashMap::new();
        // 批 M（Debt #60，i128 通路）：ABS(i64::MIN) → 精确 9223372036854775808
        // （i64 时代溢出报错为塔边界产物——i128 通路下 i64::MIN 可精确表达，
        // 行为变化属精确化改善；spq_m_i64_min_expressible_exact 查询文本锚同面）
        let e = E::FunctionCall {
            iri: nn("ABS"),
            args: vec![E::Term(min_term.clone())],
        };
        let t = eval_expr(&e, &row, &ctx).expect("ABS(i64::MIN) i128 通路精确");
        match &t {
            Term::Literal(l) => {
                assert_eq!(l.lexical, "9223372036854775808", "ABS(i64::MIN) 精确");
                assert_eq!(l.datatype.as_ref().map(|d| d.0.as_str()), Some(XSD_INTEGER));
            }
            other => panic!("ABS 应产出 xsd:integer 字面量: {other:?}"),
        }
        // 批 Q2（ADR-Q2-2 无界塔）：i128::MIN ABS → BigInt 晋升精确出，
        // 溢出错误面退役（旧 F&O FOAR0002 值错误行为为塔边界产物，随无界塔消解）
        let min128_term = Term::Literal(Literal {
            lexical: "-170141183460469231731687303715884105728".into(),
            datatype: Some(nn(XSD_INTEGER)),
            lang: None,

            dir: None,
        });
        let e = E::FunctionCall {
            iri: nn("ABS"),
            args: vec![E::Term(min128_term)],
        };
        let t = eval_expr(&e, &row, &ctx).expect("ABS(i128::MIN) BigInt 晋升精确");
        match &t {
            Term::Literal(l) => {
                assert_eq!(
                    l.lexical, "170141183460469231731687303715884105728",
                    "ABS(i128::MIN) 精确"
                );
                assert_eq!(l.datatype.as_ref().map(|d| d.0.as_str()), Some(XSD_INTEGER));
            }
            other => panic!("ABS 应产出 xsd:integer 字面量: {other:?}"),
        }
        // ROUND(i64::MIN) → 恒等（i64 精确直出，不丢精度）
        let e = E::FunctionCall {
            iri: nn("ROUND"),
            args: vec![E::Term(min_term)],
        };
        let t = eval_expr(&e, &row, &ctx).unwrap();
        match &t {
            Term::Literal(l) => {
                assert_eq!(
                    l.lexical, "-9223372036854775808",
                    "ROUND(i64::MIN) 恒等精确"
                );
                assert_eq!(l.datatype.as_ref().map(|d| d.0.as_str()), Some(XSD_INTEGER));
            }
            other => panic!("ROUND 应产出 xsd:integer 字面量: {other:?}"),
        }
    }
}
