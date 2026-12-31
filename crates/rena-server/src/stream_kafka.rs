//! 批 BY（ADR-BY4 + ADR-BY7）：Kafka 流适配层——rena-storage `StreamSource`
//! trait 的 rskafka 实现 + `--stream-kafka` CLI spec 解析面。
//! 设计圣经：`specs/2026-09-04-batchby-stream-ingestion-design/spec.md`。
//!
//! ## 模块形态（feature 门控一分为二）
//!
//! - **解析面**（`KafkaStreamConfig` / `StreamFromCli` / `StreamFormatCli` /
//!   `parse_stream_spec`）：纯字符串处理零外部依赖，**默认构建常驻**——
//!   装配层（rena `--stream-kafka`）在 feature 关时也要能给出精确
//!   解析错误，且解析单测（tests/srv_kafka_cfg.rs）默认面下即跑。
//! - **适配器**（`KafkaStreamSource`）：`#[cfg(feature = "kafka")]`——
//!   rskafka + tokio 两个可选依赖只随 feature 进构建（依赖卫生先例：
//!   批 AM rena-rdf format-* 三 features / 批 BU storage raft feature）。
//!
//! ## 异步垫片选型论证（ADR-BY4 实装裁决）
//!
//! `StreamSource::poll_batch` 是同步签名（引擎零网络依赖铁律——storage
//! 不引 tokio），而 rskafka 0.6.0 全异步且内部 `tokio::spawn` 后台任务
//! （messenger 连接泵）。候选消解：
//! - (a) `Handle::block_on` 持外部 runtime 句柄——否决：poll_batch 调用
//!   线程可能是另一个 tokio runtime 的 worker（ADR-BY5 消费 task 形态），
//!   嵌套 block_on 直接 panic（"Cannot start a runtime from within a runtime"）；
//! - (b) 每次 poll 临时建 runtime——否决：连接/元数据缓存随 runtime 一起
//!   销毁，每批重建 TCP + metadata，且 messenger 后台任务无处存活；
//! - (c) **专用 std 线程自持 current_thread runtime + std::sync::mpsc
//!   命令/响应通道**（采纳）——与批 AR rena-neurosym「同步签名 × reqwest
//!   blocking」std 线程垫片、批 BU 传输 sender 线程同族先例：runtime 与
//!   PartitionClient 生命周期 = source 生命周期；poll_batch 可在任意线程
//!   调用（含他 runtime 的 worker——阻塞点是 std channel recv，无 runtime
//!   嵌套面）；关停 = 命令通道关闭 → 线程有序退出 → Drop join 收敛。
//!
//! ## 单分区边界（ADR-BY7-①）
//!
//! 每流绑单分区（spec `?partition=N` 缺省 0）：Kafka offset 仅分区内单调，
//! 跨分区「最大 offset」无意义。topic 多分区不拒（其他分区可能归别的流/
//! 应用），本流只消费所绑分区。游标 = 控制图单点（rena-storage 摄入管线
//! 每批恢复后经 `seek` 对齐本适配器消费点）。
//!
//! ## 其余钉版（ADR-BY7-②③④）
//!
//! - fetch 参数：min_bytes=1 / max_bytes=8MB 护栏 / max_wait_ms=500（空转
//!   退避与 ADR-BY5 50ms→1s 叠加由 ingestor 侧控制）；
//! - tombstone（record.value=None）跳过不计死信（spec §5 流中删除非目标）；
//! - `latest_offset()` 首查缓存（`get_offset(OffsetAt::Latest)`）——
//!   from=Latest 首决断消费点，缓存防每批往返；查询失败 = None 不缓存。

use rena_storage::stream::{StreamFormat, StreamFrom, DEFAULT_STREAM_BATCH_SIZE};

/// batch 参数上限护栏（ADR-BY4 spec `?batch=`；单批 1 万条封顶——
/// 摄入侧单事务规模与 fetch max_bytes 8MB 双重护栏的下界保持者）
pub const MAX_STREAM_BATCH: usize = 10_000;

/// CLI 侧起始消费点枚举（缺省 Earliest——诚实口径，spec §6 风险表）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamFromCli {
    #[default]
    Earliest,
    Latest,
}

impl StreamFromCli {
    /// 映射引擎侧枚举（rena-storage `StreamFrom`——装配层接线单源）
    pub fn to_engine(self) -> StreamFrom {
        match self {
            StreamFromCli::Earliest => StreamFrom::Earliest,
            StreamFromCli::Latest => StreamFrom::Latest,
        }
    }
}

/// CLI 侧消息载荷格式枚举（缺省 NTriples——spec §1.2-④）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamFormatCli {
    #[default]
    NTriples,
    Turtle,
}

impl StreamFormatCli {
    /// 映射引擎侧枚举（rena-storage `StreamFormat`）
    pub fn to_engine(self) -> StreamFormat {
        match self {
            StreamFormatCli::NTriples => StreamFormat::NTriples,
            StreamFormatCli::Turtle => StreamFormat::Turtle,
        }
    }
}

/// Kafka 流配置（`--stream-kafka` 单流解析产物——ADR-BY4）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KafkaStreamConfig {
    /// 流名（进控制图/死信图 IRI 段——白名单 [A-Za-z0-9_-]{1,64}）
    pub name: String,
    /// bootstrap brokers（host:port 逗号分隔列表）
    pub brokers: Vec<String>,
    /// topic
    pub topic: String,
    /// 绑定分区（缺省 0——ADR-BY7-① 单分区边界）
    pub partition: i32,
    /// 无游标时起始消费点（缺省 Earliest）
    pub from: StreamFromCli,
    /// 载荷格式（缺省 NTriples）
    pub format: StreamFormatCli,
    /// 单批条数（缺省 500 = rena-storage DEFAULT_STREAM_BATCH_SIZE，
    /// 上限 [`MAX_STREAM_BATCH`]）
    pub batch: usize,
}

/// 流名白名单校验（fail-closed）：`[A-Za-z0-9_-]{1,64}`——进命名图 IRI
/// 段（`urn:rena:sys:stream:{name}`），冒号/斜杠等分隔符字符一并排除
fn validate_stream_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("流名为空（要求 [A-Za-z0-9_-]{1,64}，进命名图 IRI 段）".to_string());
    }
    if name.len() > 64 {
        return Err(format!(
            "流名超长（{} 字符 > 64 上限）：{name:?}",
            name.len()
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!("流名含非法字符（仅允许 [A-Za-z0-9_-]）：{name:?}"));
    }
    Ok(())
}

/// 解析 `--stream-kafka` 单流 spec（ADR-BY4 配置面）：
/// `<name>=<brokers>/<topic>[?from=latest&format=turtle&batch=500&partition=1]`
///
/// - brokers 逗号分隔（host:port），至少一个非空段；
/// - 参数表只认 `from`（earliest|latest）/ `format`（ntriples|nt|turtle）/
///   `batch`（1..=10_000）/ `partition`（>=0 整数）；未知参数、重复参数、
///   非法值一律 fail-closed 精确文案 Err；
/// - 缺省：from=earliest / format=ntriples / batch=500 / partition=0。
pub fn parse_stream_spec(spec: &str) -> Result<KafkaStreamConfig, String> {
    let (name, rest) = spec.split_once('=').ok_or_else(|| {
        format!(
            "stream spec 缺 '='（形态 <name>=<brokers>/<topic>[?from=..&format=..&batch=..&partition=..]）：{spec:?}"
        )
    })?;
    validate_stream_name(name)?;
    let (target, query) = match rest.split_once('?') {
        Some((t, q)) => (t, Some(q)),
        None => (rest, None),
    };
    let (brokers_raw, topic) = target
        .split_once('/')
        .ok_or_else(|| format!("stream spec 目标缺 '/'（<brokers>/<topic>）：{target:?}"))?;
    if brokers_raw.is_empty() {
        return Err("brokers 为空（逗号分隔 host:port 列表，至少一个）".to_string());
    }
    if brokers_raw.split(',').any(|b| b.is_empty()) {
        return Err(format!(
            "brokers 含空段（逗号分隔 host:port）：{brokers_raw:?}"
        ));
    }
    let brokers: Vec<String> = brokers_raw.split(',').map(str::to_string).collect();
    if topic.is_empty() {
        return Err("topic 为空".to_string());
    }
    if topic.contains('/') {
        return Err(format!("topic 含 '/'（单 topic 名）：{topic:?}"));
    }

    let mut from = StreamFromCli::default();
    let mut format = StreamFormatCli::default();
    let mut batch = DEFAULT_STREAM_BATCH_SIZE;
    let mut partition: i32 = 0;
    if let Some(q) = query {
        // 已出现参数键跟踪（重复参数 fail-closed——静默覆盖是配置事故源）
        let mut seen: Vec<&str> = Vec::new();
        for pair in q.split('&') {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| format!("stream 参数缺 '='：{pair:?}"))?;
            if seen.contains(&key) {
                return Err(format!("重复 stream 参数：{key:?}"));
            }
            seen.push(key);
            match key {
                "from" => {
                    from = match value {
                        "earliest" => StreamFromCli::Earliest,
                        "latest" => StreamFromCli::Latest,
                        _ => {
                            return Err(format!("from 取值非法：{value:?}（允许 earliest|latest）"))
                        }
                    };
                }
                "format" => {
                    format = match value {
                        "ntriples" | "nt" => StreamFormatCli::NTriples,
                        "turtle" => StreamFormatCli::Turtle,
                        _ => {
                            return Err(format!(
                                "format 取值非法：{value:?}（允许 ntriples|nt|turtle）"
                            ))
                        }
                    };
                }
                "batch" => {
                    let n: usize = value.parse().map_err(|_| {
                        format!("batch 取值非法：{value:?}（1..={MAX_STREAM_BATCH} 整数）")
                    })?;
                    if n == 0 || n > MAX_STREAM_BATCH {
                        return Err(format!("batch 越界：{n}（允许 1..={MAX_STREAM_BATCH}）"));
                    }
                    batch = n;
                }
                "partition" => {
                    let n: i32 = value
                        .parse()
                        .map_err(|_| format!("partition 取值非法：{value:?}（非负整数）"))?;
                    if n < 0 {
                        return Err(format!("partition 取值非法：{n}（必须 >= 0）"));
                    }
                    partition = n;
                }
                _ => {
                    return Err(format!(
                        "未知 stream 参数：{key:?}（允许 from/format/batch/partition）"
                    ))
                }
            }
        }
    }
    Ok(KafkaStreamConfig {
        name: name.to_string(),
        brokers,
        topic: topic.to_string(),
        partition,
        from,
        format,
        batch,
    })
}

// ============ ADR-BY4 适配器（feature kafka 门控——rskafka/tokio 只在开启时进构建） ============

#[cfg(feature = "kafka")]
mod kafka_imp {
    use super::KafkaStreamConfig;
    use rena_storage::stream::{StreamRecord, StreamSource};
    use rskafka::client::partition::{OffsetAt, PartitionClient, UnknownTopicHandling};
    use rskafka::client::ClientBuilder;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::thread::JoinHandle;

    /// fetch 下限字节（立即返回可用数据——ADR-BY7-④）
    const FETCH_MIN_BYTES: i32 = 1;
    /// fetch 上限字节护栏（ADR-BY7-④ 8MB）
    const FETCH_MAX_BYTES: i32 = 8 * 1024 * 1024;
    /// fetch 最长等待毫秒（ADR-BY7-④——空转退避叠加由 ingestor 侧控制）
    const FETCH_MAX_WAIT_MS: i32 = 500;

    /// 工作线程命令（响应经随命令携带的 oneshot channel 回传）
    enum Cmd {
        Fetch {
            offset: i64,
            resp: Sender<Result<(Vec<rskafka::record::RecordAndOffset>, i64), String>>,
        },
        LatestOffset {
            resp: Sender<Result<i64, String>>,
        },
    }

    /// Kafka 流源（rena-storage `StreamSource` 的 rskafka 实现——单分区绑）。
    /// 内部形态见模块注释「异步垫片选型论证」：专用 std 线程自持
    /// current_thread runtime，命令/响应走 std::sync::mpsc。
    pub struct KafkaStreamSource {
        cfg: KafkaStreamConfig,
        /// 命令通道（Option = Drop 先行关闭触发工作线程有序退出）
        cmd: Option<Sender<Cmd>>,
        /// 工作线程句柄（Option = Drop take 后 join 收敛）
        worker: Option<JoinHandle<()>>,
        /// 下一条待拉 offset（seek 由 ingestor 游标恢复驱动）
        next_offset: u64,
        /// from=Latest 首查缓存（OnceLock——首查成功即钉版，失败不缓存）
        latest_cache: std::sync::OnceLock<u64>,
    }

    impl KafkaStreamSource {
        /// 异步构造（ADR-BY4）：连接 broker + 建 partition client。
        /// 工作线程内完成全部 rskafka 握手（build 即 refresh_metadata）——
        /// 本函数只 spawn 线程并阻塞等工作线程回报首连结果。
        pub async fn connect(cfg: KafkaStreamConfig) -> Result<Self, String> {
            let (cmd_tx, cmd_rx) = channel::<Cmd>();
            let (ready_tx, ready_rx) = channel::<Result<(), String>>();
            let worker_cfg = cfg.clone();
            let worker = std::thread::Builder::new()
                .name(format!("rena-kafka-{}", cfg.name))
                .spawn(move || run_worker(worker_cfg, cmd_rx, ready_tx))
                .map_err(|e| format!("kafka 工作线程启动失败：{e}"))?;
            // 首连结果等待走 spawn_blocking——不阻塞调用方 runtime worker
            let ready = tokio::task::spawn_blocking(move || ready_rx.recv())
                .await
                .map_err(|e| format!("kafka 首连等待失败：{e}"))?
                .map_err(|_| "kafka 工作线程早退（首连结果未回传）".to_string())?;
            if let Err(e) = ready {
                drop(cmd_tx);
                let _ = worker.join();
                return Err(e);
            }
            Ok(Self {
                cfg,
                cmd: Some(cmd_tx),
                worker: Some(worker),
                next_offset: 0,
                latest_cache: std::sync::OnceLock::new(),
            })
        }

        /// 游标恢复对齐（ingestor 每批读控制图游标后调用——ADR-BY3）
        pub fn seek(&mut self, offset: u64) {
            self.next_offset = offset;
        }

        /// 流配置只读面（装配层记账/日志）
        pub fn config(&self) -> &KafkaStreamConfig {
            &self.cfg
        }

        /// 向工作线程发命令并同步等响应（poll_batch 可在任意线程调用——
        /// 阻塞点是 std channel recv，无 runtime 嵌套面）
        fn call<T>(&self, mk: impl FnOnce(Sender<Result<T, String>>) -> Cmd) -> Result<T, String> {
            let cmd = self
                .cmd
                .as_ref()
                .ok_or_else(|| "kafka 源已关闭".to_string())?;
            let (resp_tx, resp_rx) = channel();
            cmd.send(mk(resp_tx))
                .map_err(|_| "kafka 工作线程已退出".to_string())?;
            resp_rx
                .recv()
                .map_err(|_| "kafka 工作线程响应中断".to_string())?
        }
    }

    impl StreamSource for KafkaStreamSource {
        /// 拉批（至多 max 条）：fetch_records(next_offset, 1, 8MB, 500ms) →
        /// RecordAndOffset 序列映射 StreamRecord（cursor = partition 字符串；
        /// tombstone 跳过不计死信——ADR-BY7-③）；next_offset 推进到本批
        /// 已消费段最大 offset+1（截断时停在截断点——未返回段下次重拉，
        /// 不丢不重）。broker 错误 → Err（退避重试归 ingestor 侧）。
        fn poll_batch(&mut self, max: usize) -> Result<Vec<StreamRecord>, String> {
            let offset = i64::try_from(self.next_offset)
                .map_err(|_| format!("next_offset 超 i64 值域：{}", self.next_offset))?;
            let (records, _high_watermark) = self.call(|resp| Cmd::Fetch { offset, resp })?;
            let mut out: Vec<StreamRecord> = Vec::new();
            let mut consumed_next: Option<u64> = None;
            for ro in records {
                if out.len() >= max {
                    break;
                }
                let off = u64::try_from(ro.offset)
                    .map_err(|_| format!("kafka 非法负 offset：{}", ro.offset))?;
                // 消费点推进先于 tombstone 判定——全 tombstone 批也照常前进
                consumed_next = Some(off + 1);
                let Some(value) = ro.record.value else {
                    continue;
                };
                out.push(StreamRecord {
                    cursor: self.cfg.partition.to_string(),
                    offset: off,
                    payload: value,
                });
            }
            if let Some(next) = consumed_next {
                self.next_offset = next;
            }
            Ok(out)
        }

        fn describe(&self) -> String {
            format!(
                "kafka://{}/{}#{}",
                self.cfg.brokers.join(","),
                self.cfg.topic,
                self.cfg.partition
            )
        }

        /// from=Latest 消费点：首查 get_offset(OffsetAt::Latest) 成功即缓存
        /// （水位前移不回追——首决断钉死由 ingestor 游标持久化保证）；
        /// 查询失败 = None 不缓存（下次重试）。
        fn latest_offset(&self) -> Option<u64> {
            if let Some(v) = self.latest_cache.get() {
                return Some(*v);
            }
            let v = self
                .call(|resp| Cmd::LatestOffset { resp })
                .ok()
                .and_then(|v| u64::try_from(v).ok())?;
            let _ = self.latest_cache.set(v);
            Some(v)
        }
    }

    impl Drop for KafkaStreamSource {
        fn drop(&mut self) {
            // 关闭命令通道 → 工作线程 recv 失败有序退出（runtime/client
            // 在线程内 drop，连接有序关闭）→ join 收敛线程句柄
            drop(self.cmd.take());
            if let Some(h) = self.worker.take() {
                let _ = h.join();
            }
        }
    }

    /// 工作线程主体：建 runtime → 首连（结果回传 ready）→ 命令循环
    /// （channel 关闭即退出）。
    fn run_worker(cfg: KafkaStreamConfig, rx: Receiver<Cmd>, ready: Sender<Result<(), String>>) {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = ready.send(Err(format!("tokio current_thread runtime 构建失败：{e}")));
                return;
            }
        };
        let pc = match rt.block_on(connect_inner(&cfg)) {
            Ok(pc) => pc,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        if ready.send(Ok(())).is_err() {
            return; // 调用方已放弃（connect 等待侧失败）
        }
        while let Ok(cmd) = rx.recv() {
            match cmd {
                Cmd::Fetch { offset, resp } => {
                    let r = rt
                        .block_on(pc.fetch_records(
                            offset,
                            FETCH_MIN_BYTES..FETCH_MAX_BYTES,
                            FETCH_MAX_WAIT_MS,
                        ))
                        .map_err(|e| {
                            format!(
                                "kafka fetch_records（{}#{} @{}）：{e}",
                                cfg.topic, cfg.partition, offset
                            )
                        });
                    let _ = resp.send(r);
                }
                Cmd::LatestOffset { resp } => {
                    let r = rt.block_on(pc.get_offset(OffsetAt::Latest)).map_err(|e| {
                        format!(
                            "kafka get_offset(Latest)（{}#{}）：{e}",
                            cfg.topic, cfg.partition
                        )
                    });
                    let _ = resp.send(r);
                }
            }
        }
    }

    /// 首连：ClientBuilder → partition_client（UnknownTopicHandling::Error
    /// = 未知 topic/分区 fail-closed 直接报错，不做静默重试）
    async fn connect_inner(cfg: &KafkaStreamConfig) -> Result<PartitionClient, String> {
        let client = ClientBuilder::new(cfg.brokers.clone())
            .build()
            .await
            .map_err(|e| {
                format!(
                    "kafka client 构建失败（brokers={}）：{e}",
                    cfg.brokers.join(",")
                )
            })?;
        // client 随作用域 drop 无损——PartitionClient 内部 Arc 共享连接层
        client
            .partition_client(
                cfg.topic.clone(),
                cfg.partition,
                UnknownTopicHandling::Error,
            )
            .await
            .map_err(|e| {
                format!(
                    "kafka partition client 失败（{}#{}）：{e}",
                    cfg.topic, cfg.partition
                )
            })
    }
}

#[cfg(feature = "kafka")]
pub use kafka_imp::KafkaStreamSource;
