# rena CLI 全参数参考（`serve` 子命令，v0.12.0）

> **真源指针**：参数真源（SSOT）为 `crates/rena/src/main.rs` 与 `crates/rena/src/ui_options.rs` 中 clap 的定义（含 doc 注释、默认值、可重复性）。本文覆盖 `serve` 全部 **69 项**配置参数及全部对外保留环境变量；任何增删改均须同步回刷本文件。核对命令：`rena serve --help`。

## 参数传递形态与对外环境变量附录

rena 通过 **CLI flag**（`rena serve [OPTIONS]`）与**对外保留环境变量**完成配置；同时配置时遵循 **CLI flag > 环境变量 > `--memory-budget-mb` 预算派生 > 引擎默认值** 优先级：

| 环境变量 | 对应 CLI 参数 | 默认值 | 作用说明 |
|---|---|---|---|
| `RENA_MEMORY_BUDGET_MB` | `--memory-budget-mb` | `0`（既有默认） | `#192` 进程级统一内存总预算控制器（MiB；`0` = 使用既有各自默认值；`>= 64` 按 `max(20%·M, 32 MiB)` 保留与池内 `34/15/12/10/11/6/6/3/3` 自动派生全部子系统缓存/查询池及冻结/WAL 阈值；`1..63` 启动 Fail-Fast） |
| `RENA_WAL_CHECKPOINT_MB` | `--wal-checkpoint-mb` | `1024` | `#192` WAL 累计字节触发自动检查点阈值（MiB；启用预算时默认派生为 `M.clamp(512, 2048)`，`0` = 禁用字节阈值） |
| `RENA_IFA_CACHE_MAX_MB` | `--ifa-cache-max-mb` | `16` | `#192` `ColdDenseSubjects`（`RDS v1`）64 分片有界页缓存上限（MiB；`0` = 禁用并直穿冷段与热集） |
| `RENA_RDF12_CACHE_MAX_MB` | `--rdf12-cache-max-mb` | `16` | `#192` RDF 1.2 `triple_term` 与 `.rtt`/`.rrx` 64 分片有界页缓存上限（MiB） |
| `RENA_RDF12_FREEZE_THRESHOLD` | `--rdf12-freeze-threshold` | `250000` | `#192` 运行期触发 `tt_hot` 增量冻结至 `cold_tt_e<seq>.rtt` 的阈值（条；`0` = 仅 `checkpoint` 冻结） |
| `RENA_DICT_CACHE_MAX_MB` | `--dict-cache-max-mb` | `64` | 磁盘词典字符串 64 分片 CLOCK 热缓存上限（MiB；`0` = 禁用热缓存，冷词直读 `str_store.dat`） |
| `RENA_PAGE_CACHE_MAX_MB` | `--page-cache-max-mb` | `16` | 磁盘节点槽位页 64 分片整页 CLOCK 缓存上限（MiB；`0` = 禁用页缓存） |
| `RENA_STORAGE_IFA` | `--storage-ifa` | `off`（`rena serve`） | 按需启停 IFA 邻接快照维护（`on\|off`）；默认 `off` 省去默认图全量出/入边邻接副本，切换 `on` 打开历史目录时自动校验并全量自愈重建 |
| `RENA_STORAGE_COLD_TIER` | `--storage-cold-tier` | `on` | 启停存储冷热分层压缩引擎（`on\|off`；启用时以 `im::OrdSet` 热增量 + 不可变 `RCIC v1` 冷块压缩大幅压降常驻内存） |
| `RENA_COLD_READ_MODE` | `--cold-read-mode` | `auto` | 冷压缩段只读区访问模式（`auto\|mmap\|paged\|in-memory`；`auto` 在 Unix 选 `mmap`、Windows 选 `paged`） |
| `RENA_COLD_FREEZE_THRESHOLD` | `--cold-freeze-threshold` | `250000` | 运行期触发增量 `minor_freeze` 的热插入阈值（条；`0` = 仅在 `checkpoint` 冻结） |
| `RENA_COLD_CACHE_MAX_MB` | `--cold-cache-max-mb` | `32` | `ColdRegion::Paged` 64 分片 4KB CLOCK 有界缓存上限（MiB） |
| `RENA_STORAGE_VERIFY_ON_OPEN` | `--storage-verify-on-open` | `fast` | `#194` `v8` 磁盘打开期校验强度（`fast` = 超块 + `RMNF v1` 清单 CRC + 首尾 64 KiB 摘要 + WAL 增量校；`full` = 全段块级 CRC32 + 全页 `nodes.dat` + 流式 `RST8` 全量巡检） |
| `RENA_DATA_DIR` | `bulk-load --dir` | 无 | `#195` `rena bulk-load` 离线装载目标 `v8` 数据目录 |
| `RENA_TENANT` | `bulk-load --tenant` | `1` | `#195` `rena bulk-load` 默认租户编号 |
| `RENA_BULK_LOAD_MEMORY_MB` | `bulk-load --memory-budget-mb` | `1024` | `#195` `rena bulk-load` 有界内存预算（MiB，`>= 64`，`< 64` Fail-Fast） |
| `RENA_BULK_LOAD_THREADS` | `bulk-load --threads` | `min(物理并发, 16)` | `#195` `rena bulk-load` 并发解析与分片工作线程数 |
| `RENA_BULK_LOAD_VERIFY` | `bulk-load --verify` | `fast` | `#195` `rena bulk-load` 装载后 `v8` 自检强度（`none\|fast\|full`） |
| `RENA_DICT_FORWARD_CACHE_MAX_MB` | `--dict-forward-cache-max-mb` | `32` | `#191` `NodeStore::forward_cache` 64 分片 CLOCK 热缓存上限（MiB；`0` = 禁用正反查热缓存直穿冷段与热表；受 `RENA_STORAGE_COLD_TIER` 协同总控） |
| `RENA_DICT_STR_INDEX_CACHE_MAX_MB` | `--dict-str-index-cache-max-mb` | `16` | `#191` `NodeStore::str_index_cache` 64 分片 CLOCK 热缓存上限（MiB；`0` = 禁用字符串偏移热缓存直穿冷段与热表） |
| `RENA_DICT_FREEZE_THRESHOLD` | `--dict-freeze-threshold` | `250000` | `#191` `forward_hot + str_index_hot` 触发运行期 5 阶段词典 `minor_freeze` 的阈值（条；`0` = 仅 `checkpoint` 冻结；需 `RENA_STORAGE_COLD_TIER=on` 生效） |
| `RENA_AUX_CACHE_MAX_MB` | `--aux-cache-max-mb` | `128` | `ec_cache + stats_cache + srl_rulesets_cache` 三类服务层辅助缓存的**跨表统一总预算**上限（MiB，每表软条目上限 `256`，超额全局 LRU 驱逐，单条超限旁路） |
| `RENA_GLOBAL_QUERY_MEMORY_MB` | `--global-query-memory-mb` | `2048` | 跨并发查询全局内存池预算（MiB；`0` = 关闭），覆盖 SPARQL `/query`、`/sparql` 与 GSP `GET/HEAD /data`（含流式响应体生命周期），满池返回 `503 Service Unavailable` + `Retry-After: 1` |
| `RENA_QUERY_VECTORIZED` | 无（仅 env） | `1`（启用） | 启停 `#155` SPARQL 1024 行列块 SIMD 向量化与融合执行路径（设为 `0`/`false`/`off`/`no` 退回纯标量 `RowStream`；进程首次查询以 `OnceLock` 固化生效） |
| `RENA_QUERY_PARALLEL_WORKERS` | 无（仅 env） | `min(逻辑核数, 8)` | `#155` `MorselPool` 有界并行波次工作线程数上限（默认夹紧 `1..=8`，显式覆写夹紧 `1..=32`；设为 `1` 时跳过多线程并行调度，进程首次查询 `OnceLock` 生效） |
| `RENA_HNSW_CACHE_MAX_ENTRIES` | `--hnsw-cache-max-entries` | `64` | 跨数据集/图/字段 `hnsw_cache` 最大缓存条目数（运行时夹紧 `>= 1`） |
| `RENA_HNSW_CACHE_MAX_MB` | `--hnsw-cache-max-mb` | `512` | 跨数据集/图/字段 `hnsw_cache` 估算内存上限（MiB，超出按 LRU 驱逐；运行时夹紧 `>= 1`） |
| `RENA_LOAD_ROOTS` | `--load-root` | 空（全拒） | 以 `;` 分隔的 `/update` `LOAD` 本地路径白名单根，与 `--load-root` 合并生效 |
| `RENA_PROVIDER_KEY_{NAME}` | 无（仅 env） | 无 | embedding/scorer provider API key 注入通道（`{NAME}` 为 provider 名大写化下划线形态，如 `RENA_PROVIDER_KEY_OPENAI`）；严禁进 CLI 参数与日志 |
| `_RJEM_MALLOC_CONF` | 无（仅 Linux env） | `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:1000` | Linux 默认内置 `jemalloc 5.4` 运行时参数覆写（默认 1s 后台页归还，无需再设置 `MALLOC_ARENA_MAX`） |
| `NO_PROXY` / `no_proxy` | 无（标准网络 env） | 宿主机默认 | 含 `127.0.0.1,localhost` 时确保本机回环请求绕过 HTTP 代理 |

> **关于 `VmRSS` 内存最大值控制边界**：
> - **操作系统硬顶**：应用层环境变量无法替代 Linux kernel cgroup 硬限；生产部署须通过 Docker `--memory=<limit>` / Kubernetes `resources.limits.memory` 设置进程 `VmRSS` 硬上界。
> - **应用层软预算协同**：上述 5 项内存治理环境变量（`RENA_DICT_CACHE_MAX_MB` / `RENA_PAGE_CACHE_MAX_MB` / `RENA_STORAGE_IFA` / `RENA_AUX_CACHE_MAX_MB` / `RENA_GLOBAL_QUERY_MEMORY_MB`）+ `RENA_HNSW_CACHE_MAX_MB` 负责把全部可控缓存与并发查询峰值压在硬顶之内、拒绝过载并返回 `503 + Retry-After: 1`（防 OOM Kill）。
> - **不可压缩与冷热分层底盘边界**：自 `#154`/`#191`/`#192`/`#194` 起，默认写入格式升级至 **`fmt v8` 统一压缩权威 LSM 引擎**（`96B` 双槽超块 + `RMNF v1` 清单 + `NODE v2` `27B` 槽 + `RST8` 前缀仓 + `RDIC v2` 词典 SST + `RCIC v1` 索引 SST + `RCDL v1` 墓碑 + `RDS v1`/`RTT v1`/`RRX v1`，彻底退役双份索引文件与 `ckpt.intent`），`dirty_slots` 经 `CDLT v2` (`72B`) 伴生溢写；生产建议直接指定 `--memory-budget-mb`（实测 1 亿唯一三元组无 Swap：总落盘 `3,909 MiB` `-75.1%`，`1G/1G --memory-budget-mb 640` `--storage-verify-on-open fast` 冷重开 **`0.38s`** 空闲 `RssAnon 6.09 MiB` / `VmRSS 230.78 MiB`，`--storage-verify-on-open full` 全盘块级巡检 **`16.42s`** `RssAnon 27.81 MiB` 零 OOM）。容量规划建议：`容器硬顶 >= --memory-budget-mb + Linux 文件页缓存预留`。

其余服务配置经 CLI flag 传递。多数可选 flag 缺省不传即代表对应能力禁用或取引擎缺省值。

## 连接与存储

### 基础连接与存储参数

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--port <PORT>` | u16 | `3030` | HTTP 监听端口 |
| `--storage <STORAGE>` | 枚举：`memory` \| `disk` | `memory` | 存储引擎选择。`memory` = 内存引擎；`disk` = 落盘引擎（`v8` 统一压缩权威 LSM + WAL + MVCC，格式 `fmt v8`，只读兼容 `v4`–`v7`），须同时配 `--dir` |
| `--dir <DIR>` | 路径 | 无（`--storage disk` 时必填） | 落盘数据目录。`--storage disk` 时必填，解析期拦截（缺失即启动报错，不静默回退） |
| `--load <LOAD>` | 文件路径 | 不传 | 启动时加载的 Turtle 文件 |

## 数据集与装载

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--dataset-name <DATASET_NAME>` | 字符串 | `default` | 单 dataset 注册名（对齐客户端 `{base}/dataset/{ds}/sparql` 等路由习惯） |
| `--load-root <LOAD_ROOT>` | 路径（**可重复**） | 不传 = 空白名单 | `/update` 端点 `LOAD` 本地路径白名单根。另支持 env `RENA_LOAD_ROOTS` 以 `;` 分隔合并。**空白名单 = 一切本地 LOAD 拒绝** |
| `--union-default-graph <DATASET>` | 数据集名（**可重复**） | 不传 = 关 | `unionDefaultGraph` 数据集开关。开启后无 `GRAPH` 的 BGP 在「默认图 ∪ 全部命名图」上匹配（同 `(s,p,o)` 去重），对齐 Jena TDB2 语义 |
| `--union-default-graph-dynamic` | 布尔 flag | `false` | 经 `/$/datasets` admin API **动态建库**的 dataset 默认开启 `unionDefaultGraph` |
| `--max-datasets <N>` | usize | 不传 = 无上限 | dataset 数量配额上限。含静态注册库计数，动态建库（`POST /$/datasets`）超限返回 429 |

## 认证与安全

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--auth <USER:PASS>` | `user:pass`（**可重复** = 多用户） | 不传 = 认证禁用 | Basic 认证凭证。启用后除探活端点（`/v1/health`、`/$/health`、`/$/ping`、`/dataset/$/ping`）外全保护；常量时间比较。开发态可用，生产建议改用 `--auth-file` |
| `--auth-file <PATH>` | 文件路径 | 不传 | argon2id 哈希凭证文件。支持两段 `user:PHC`、三段 `tenant:user:PHC`、四段 `user:PHC:principal:max_profile` 与五段 `tenant:user:PHC:principal:max_profile`（`#` 注释/空行跳过；推荐 `m=19456,t=2,p=1`）；与 `--auth` 并用时同键以文件为准 |
| `--auth-principal <SPEC>` | `[tenant:]user=principal[:max_profile]`（**可重复**） | 未声明账号默认 fail-closed 为 `autonomous_agent:agent` | 为已配置的 `--auth` / `--auth-file` 账号绑定主体分类（`autonomous_agent` / `human_author` / `trusted_platform_proxy` / `system_admin`）与 `/mcp` 最高档案（`agent` / `author` / `admin`），贯彻 `DEC-016` 单调夹紧 |
| `--auth-markings <SPEC>` | `[tenant:]user=allow=M1,M2;deny=D1`（**可重复**） | 默认皆空 Fail-Closed | 为已配置的 `--auth` / `--auth-file` 账号绑定 Mandatory RLS marking 集合（`#216`；配合 `/admin/markings` 与受滤查询端点实施强制视图隔离） |
| `--acl-file <PATH>` | 文件路径 | 不传 | per-dataset ACL 规则文件。每行 `[tenant:]user=datasets,r|rw|rwa`，`*` 双侧通配，`#` 注释/空行跳过；**未匹配 = 拒（fail-closed）**。须与 `--auth`/`--auth-file` 同时启用 |
| `--rate-limit <N>` | 次数/分钟 | 不传 = 禁用 | 速率限制：每 key 每分钟 N 次。key = 认证用户（租户:用户）优先，未认证请求取客户端 IP；超限 429 + `Retry-After`；探活端点豁免 |
| `--rate-limit-burst <B>` | 次数/秒 | 不传 = 单窗退化形态 | 速率限制突发粒度：任意 1 秒内至多 B 次。缺省 = `--rate-limit N`；**须与 `--rate-limit` 同启** |
| `--tls-cert <PEM>` | PEM 文件路径 | 不传 = HTTP | TLS 证书 PEM。与 `--tls-key` 成对给出后直接启用 HTTPS 监听（rustls ring provider） |
| `--tls-key <PEM>` | PEM 文件路径 | 不传 | TLS 私钥 PEM。与 `--tls-cert` 成对（任一单独给出即解析期报错） |

## 集群高可用

> 四参数全不传 = 单机模式（缺省）。给出 `--cluster-init` 即启用集群模式——运行期同时要求 `--storage disk` + `--dir <PATH>`（缺失启动报错）。部署与读写语义详见 [deployment.md](deployment.md#场景六集群高可用部署)。

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--cluster-init <IDS>` | 逗号分隔节点号（如 `"1,2,3"`） | 不传 = 单机 | 集群模式：初始成员表（**全节点同参**）。启用后本进程全部 dataset 以单 dataset 一个 Raft 组复制（写须发往 leader，`/$/cluster/status` 可观测）。**requires：`--cluster-node-id`** |
| `--cluster-node-id <N>` | u64 | 不传 | 本节点号（组内 voter id，全组一致编号）。**须在 `--cluster-init` 成员表内** |
| `--cluster-peer <N=ADDR>` | `节点号=http://host:port`（**可重复**） | 不传 | 对端地址（node_id → 地址；自身 id 条目自动忽略）。对端间经内部消息端点 `POST /cluster/internal/v7/msg/{dataset}` 互通（旧路径 `/cluster/internal/msg/{dataset}` 在启用集群模式的 `v7` 节点返回 `409 Conflict`） |
| `--cluster-secret <S>` | 字符串 | 不传 = 空串 | 集群内部共享密钥（`X-Cluster-Secret` 头校验，全节点一致；secret 不符返回 401）。**requires：`--cluster-init`**。跨不可信网段建议叠加网络层加密 |

## 备份与恢复

> 备份单位 = 单 dataset（`.rnbk` 单文件自包含：快照体 + 增量段）；恢复 = 离线 CLI 新目录动作。用法详见 [operations.md](operations.md#3-备份与恢复pitr)。

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--backup-dir <PATH>` | 路径 | 不传 = 备份端点禁用（503） | 备份文件落盘目录。配置后启用 `POST /$/datasets/{ds}/backup?to=<文件名>` 在线备份（Admin 档；`to=` 仅允许 `[A-Za-z0-9._-]` 长度 ≤128；集群形态限 leader）。响应记录 `maxTxid`（PITR 时间锚） |

## 资源护栏与内存治理

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--max-query-ms <MS>` | u64 | `0` | 查询墙钟上限毫秒。超限服务端终止返回 400（含纯统计扫描查询）；**0 = 引擎缺省 60s** |
| `--max-query-records <N>` | u64 | `0` | 单查询物化行配额。超限终止返回 400；**0 = 缺省 2000 万行** |
| `--max-query-memory-mb <MB>` | u64 | `0` | 单查询内存配额 MB。**0 = 关**；估算口径 = 行数 × 均行宽 200B 换算，与 `--max-query-records` 取 min，超限返回 400 |
| `--gsp-max-body-mb <MB>` | u64 | `0` | GSP/bulk-insert 请求体上限 MB。**0 = 缺省 2MB**；大批量装载可抬高 |
| `--dict-cache-max-mb <MB>` | usize | `64`（env `RENA_DICT_CACHE_MAX_MB`） | 磁盘词典字符串 64 分片 CLOCK 热缓存上限（MiB；`0` 禁用热缓存，未命中按 `str_index` 偏移直读 `str_store.dat`） |
| `--page-cache-max-mb <MB>` | usize | `16`（env `RENA_PAGE_CACHE_MAX_MB`） | 磁盘节点槽位页 64 分片整页 CLOCK 缓存上限（MiB；`0` 禁用页缓存） |
| `--storage-ifa <on\|off>` | 枚举：`on` \| `off` | `off`（env `RENA_STORAGE_IFA`） | 按需启停 IFA 邻接快照维护（`rena serve` 默认 `off`，`DiskDataset::open` 库默认 `true`）；切为 `on` 打开历史目录时自动核验并重建半残 IFA |
| `--storage-cold-tier <on\|off>` | 枚举：`on` \| `off` | `on`（env `RENA_STORAGE_COLD_TIER`） | 启停默认图/命名图冷热分层压缩引擎（`#154`） |
| `--cold-read-mode <MODE>` | 枚举：`auto` \| `mmap` \| `paged` \| `in-memory` | `auto`（env `RENA_COLD_READ_MODE`） | 冷段只读访问模式；不支持的平台组合（如非 Unix 选 `mmap`）在启动期 Fail-Fast 返回 `Unsupported` |
| `--cold-freeze-threshold <N>` | usize | `250000`（env `RENA_COLD_FREEZE_THRESHOLD`） | 运行期触发增量 `minor_freeze` 的热插入净记录阈值（`0` = 仅 `checkpoint` 冻结） |
| `--cold-cache-max-mb <MB>` | usize | `32`（env `RENA_COLD_CACHE_MAX_MB`） | `ColdRegion::Paged` 64 分片 4KB CLOCK 页缓存总上限（MiB） |
| `--storage-verify-on-open <MODE>` | 枚举：`fast` \| `full` | `fast`（env `RENA_STORAGE_VERIFY_ON_OPEN`） | `#194` `v8` 打开期存储校验强度（`fast` 校清单/头尾摘要实现秒级冷启；`full` 逐块逐页流式全盘巡检） |
| `--dict-forward-cache-max-mb <MB>` | usize | `32`（env `RENA_DICT_FORWARD_CACHE_MAX_MB`） | `#191` `NodeStore::forward_cache` 64 分片 CLOCK 热缓存上限（MiB；`0` = 禁用正反查热缓存并直穿冷段与热表；受 `--storage-cold-tier` 总控） |
| `--dict-str-index-cache-max-mb <MB>` | usize | `16`（env `RENA_DICT_STR_INDEX_CACHE_MAX_MB`） | `#191` `NodeStore::str_index_cache` 64 分片 CLOCK 热缓存上限（MiB；`0` = 禁用字符串偏移热缓存并直穿冷段与热表） |
| `--dict-freeze-threshold <N>` | usize | `250000`（env `RENA_DICT_FREEZE_THRESHOLD`） | `#191` 运行期触发 `forward_hot + str_index_hot` 词典微冻结的阈值（`0` = 仅 `checkpoint` 冻结） |
| `--aux-cache-max-mb <MB>` | usize | `128`（env `RENA_AUX_CACHE_MAX_MB`） | `ec_cache + stats_cache + srl_rulesets_cache` 三类辅助缓存的**跨表统一总预算**上限（MiB，每表软条目上限 `256`） |
| `--global-query-memory-mb <MB>` | usize | `2048`（env `RENA_GLOBAL_QUERY_MEMORY_MB`） | 进程级跨并发查询全局内存池预算（MiB；`0` = 关闭），覆盖 SPARQL `/query`、`/sparql` 与 GSP `GET/HEAD /data`，满池返回 `503` + `Retry-After: 1` |
| `--memory-budget-mb <MB>` | usize | `0`（env `RENA_MEMORY_BUDGET_MB`） | `#192` 进程级统一内存总预算控制器（MiB；`>= 64` 启用，`1..63` 启动 Fail-Fast，`0` 使用既有默认配额） |
| `--wal-checkpoint-mb <MB>` | usize | `1024`（env `RENA_WAL_CHECKPOINT_MB`） | `#192` WAL 累计未检查点字节上限（MiB；预算模式派生 `M.clamp(512, 2048)`，`0` = 禁用字节阈值） |
| `--ifa-cache-max-mb <MB>` | usize | `16`（env `RENA_IFA_CACHE_MAX_MB`） | `#192` `ColdDenseSubjects`（`RDS v1`）64 分片有界页缓存上限（MiB） |
| `--rdf12-cache-max-mb <MB>` | usize | `16`（env `RENA_RDF12_CACHE_MAX_MB`） | `#192` RDF 1.2 `triple_term` 与 `.rtt`/`.rrx` 64 分片有界页缓存上限（MiB） |
| `--rdf12-freeze-threshold <N>` | usize | `250000`（env `RENA_RDF12_FREEZE_THRESHOLD`） | `#192` 运行期触发 `tt_hot` 增量冻结至 `cold_tt_e<seq>.rtt` 的阈值（`0` = 仅 `checkpoint` 冻结） |

## 推理与向量

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--reasoning <MODE>` | 枚举：`owl-rl` \| `rdfs` \| `owl-el` \| `owl-ql` | 不传 = 不启用 | 推理装配。`owl-rl`（78 条规则）/ `rdfs`（15 条）与 `owl-el` 经写路径前向物化（+ `GET /dataset/{ds}/explain` 推理证明链）；`owl-ql` 采用 `PerfectRef` 查询重写（不物化，BGP 段重写为 `UNION`） |
| `--embedding-provider <SPEC>` | `NAME=ENDPOINT[,DIM=N][,MAXBATCH=B][,TIMEOUTMS=T]`（**可重复**） | 不传 | HTTP embedding provider 装配（拼接 OpenAI 兼容 `/v1/embeddings`）。**DIM 必填**；API key 走 env `RENA_PROVIDER_KEY_{NAME}` |
| `--scorer-provider <SPEC>` | 同上 SPEC 形态（**可重复**） | 不传 | HTTP scorer provider 装配（拼接 `/score`）。挂载后 `rena:score` 查询经真实 scorer 打分 + `GET /$/neurosym/models` 只读发现可用 |
| `--score-cache` | 布尔 flag | `false` | 打分缓存：`CachedScorer` 装饰器按 `(候选全输入哈希, name@version)` 键做 TTL 惰性剔除 + 容量驱逐 |
| `--score-cache-ttl-secs <SECS>` | u64 | `3600` | 缓存 TTL 秒（`--score-cache` 时生效） |
| `--score-cache-entries <N>` | u64 | `100000` | 缓存容量上限（`--score-cache` 时生效） |
| `--hnsw-cache-max-entries <HNSW_CACHE_MAX_ENTRIES>` | usize | `64`（env `RENA_HNSW_CACHE_MAX_ENTRIES`） | 跨数据集/图/字段的 `hnsw_cache` 最大缓存条目数（`#137 §8.B`；运行时夹紧 `>= 1`） |
| `--hnsw-cache-max-mb <HNSW_CACHE_MAX_MB>` | usize | `512`（env `RENA_HNSW_CACHE_MAX_MB`） | 跨数据集/图/字段的 `hnsw_cache` 估算内存上限（MiB，超出按 LRU 驱逐；运行时夹紧 `>= 1`） |

## 观测与日志

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--slow-query-ms <MS>` | u64 | `5000` | 慢查询日志阈值毫秒。查询耗时超阈值输出 WARN（含截断查询文本/ds/耗时/traceId）；**0 = 关闭** |

## 流式摄入

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--service-allowed-host <HOST>` | 可重复；host 名 | 缺省 = 仅 loopback | SPARQL `SERVICE <iri>` 联邦查询出站白名单（SSRF fail-closed；超时 10s + 结果行上限 100k） |
| `--action-webhook-allowed-host <HOST>` | 可重复；host 名 | 缺省 = 仅 loopback | ActionType `rena:webhook <url>` 异步回调出站白名单（投递失败不回滚已提交事务，结果写入审计图 `rena:webhookStatus`） |
| `--vector-field <IRI:DIM>` | 可重复；如 `https://rena.dev/mm#imageEmbedding:768` | 不传 = 仅默认 `rena:embedding` | 多模态复合向量字段声明，支持按字段独立 HNSW 索引与 sidecar 持久化 |
| `--stream-kafka <SPEC>` | 可重复；`<name>=<brokers>/<topic>[?from=earliest\|latest][&format=ntriples\|nt\|turtle][&batch=N][&partition=N]` | 不传 = 无流摄入 | Kafka 流式摄入（每批单事务含数据+游标+推理，支持重启断点续传与死信图；需 `kafka` feature，Dockerfile 默认编入） |

## OAG 与行为层

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--actions-file <PATH>` | 文件路径（Turtle） | 不传 = action 面禁用（404） | ActionType 定义文件（含 `?at a rena:ActionType`）。挂载后启用 `POST /dataset/{ds}/action/{本地名}` 与 `GET /dataset/{ds}/action`。装载 fail-fast |
| `--oag-tools-file <PATH>` | 文件路径（Turtle） | 不传 = tools 面禁用（404） | OAG tools 定义文件（`oag:DataTool\|oag:LogicTool\|oag:ActionTool`）。挂载后启用 `GET /dataset/{ds}/oag/tools` 与 `POST /dataset/{ds}/oag/tools/{name}` |

## Agent 与进程内扩展

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--agent-permissions <AGENT_PERMISSIONS>` | 文件路径（Turtle） | 不传 | Agent 权限声明文件（控制 Agent 会话写入与审批边界） |
| `--mcp-allowed-hosts <HOSTS>` | Host 列表（**可重复** + 逗号分隔） | 仅 loopback | MCP 端点的 Host 头白名单（DNS rebinding 防护）。传入即整表替换缺省 loopback 集 |

## Web UI、插件与 Living Ontology 配额控制

| 参数 | 类型/取值 | 默认值 | 说明 |
|------|-----------|--------|------|
| `--ui-public-origin <UI_PUBLIC_ORIGIN>` | Origin URL（如 `https://ops.example`） | 不传 | TLS 反向代理后的公开 UI Origin 白名单校验，不信任任意 `Forwarded` 头；未匹配跨源运维写入返回 `403` |
| `--compat-fuseki <COMPAT_FUSEKI>` | 布尔值：`true` \| `false`（显式传值） | `true` | 是否挂载内置 Fuseki 协议兼容插件 `rena.compat.fuseki`（`/dataset/{ds}/*`、`/$/`、`/ui`）。设为 `--compat-fuseki=false` 时关闭 Fuseki 兼容路由器，仅保留 `/v1/*` 与进程级 `/mcp` |
| `--disable-plugin <ID>` | 插件 ID（**可重复**） | 不传 = 全部默认启用 | 按插件 ID 禁用指定插件（如 `--disable-plugin rena.compat.fuseki`；详见 [插件开发与接入](howto/plugin-development.md) 与 `GET /v1/plugins`） |
| `--max-branches-per-dataset <N>` | `usize`（`>= 1`） | `64` | 每个 Dataset 允许的活跃 Living Ontology 因果分支上限（`WP-P3-2`）；超限返回 `429` |
| `--max-active-proposals-per-branch <N>` | `usize`（`>= 1`） | `256` | 每个分支活跃提案（`draft \| verified \| rehearsed \| approved`）上限（`WP-P3-2`）；超限返回 `429` |
| `--max-causal-payload-bytes <BYTES>` | `usize`（`>= 1`） | `2097152`（`2 MiB`） | 因果接口 Turtle / Proposal 单次载荷字节上限（`WP-P3-2`）；超限返回 `413` |
| `--gc-interval-secs <SECS>` | `u64`（`0` = 禁用） | `0` | 可选后台定时清理过期提案（`:proposals` GC）周期秒数；默认 `0`（仅按 `POST /branches/gc` 等显式触发或惰性核检） |

## 常见组合示例

### 1. 单机开发最小面

```bash
rena serve --port 3030
# memory 引擎 + default 数据集 + 无认证；浏览器打开 http://localhost:3030/ui 进入控制台
```

### 2. 生产带 auth + 护栏（落盘）

```bash
rena serve \
  --storage disk --dir /data/rena \
  --auth-file /etc/rena/auth.txt \
  --acl-file /etc/rena/acl.txt \
  --rate-limit 600 --rate-limit-burst 50 \
  --tls-cert /etc/rena/cert.pem --tls-key /etc/rena/key.pem \
  --max-datasets 20 \
  --max-query-ms 30000 --max-query-records 5000000 \
  --slow-query-ms 1000
```

其中 `/etc/rena/auth.txt` 每行如 `tenant1:alice:$argon2id$...`（PHC 串），`/etc/rena/acl.txt` 每行如 `tenant1:alice=projectA,rwa`。

### 3. 推理开启（OWL RL + 证明链）

```bash
rena serve \
  --storage disk --dir /data/rena \
  --reasoning owl-rl
# update 写路径自动物化；GET /dataset/{ds}/explain 可查推理证明链
```

### 4. 向量 provider（embedding + scorer + 打分缓存）

```bash
export RENA_PROVIDER_KEY_OPENAI=sk-...
export RENA_PROVIDER_KEY_RERANKER=...
rena serve \
  --storage disk --dir /data/rena \
  --embedding-provider "openai=https://api.example.com,DIM=1536,MAXBATCH=64" \
  --scorer-provider "reranker=https://scorer.example.com" \
  --score-cache --score-cache-ttl-secs 1800 --score-cache-entries 50000
# DIM 必填；key 仅经 env 注入，不进参数与日志
```

### 5. 集群高可用（3 节点之一）

```bash
rena serve \
  --storage disk --dir /data/rena \
  --cluster-init "1,2,3" --cluster-node-id 1 \
  --cluster-peer 2=http://n2:3030 --cluster-peer 3=http://n3:3030 \
  --cluster-secret "$CLUSTER_SECRET"
# 写发 leader（非 leader 返回 NotLeader 带 hint）；GET /$/cluster/status 观测
```

### 6. 在线备份 + PITR 恢复

```bash
# 平时：serve 配备份目录，定期在（集群形态下的）leader 上备份
rena serve --storage disk --dir /data/rena --backup-dir /backups/rena
curl -X POST 'http://127.0.0.1:3030/$/datasets/default/backup?to=backup-20260903.rnbk'
# → 200 {"dataset":"default","file":"backup-20260903.rnbk","maxTxid":42}

# 恢复：离线 CLI，全量或 PITR 到事务时点 T（T ≤ 备份点 maxTxid）
rena restore --backup /backups/rena/backup-20260903.rnbk --dir /data/rena-restored --txid 40
rena serve --storage disk --dir /data/rena-restored   # 恢复产物 = 标准单机目录直接起服
```

### 7. 纯统一网关与 ON-HDS 因果空间（卸载 Fuseki 兼容层）

```bash
rena serve --storage disk --dir ./rena-world-data --port 3080 --compat-fuseki=false
# 彻底卸载 Fuseki 兼容路由，仅对外暴露 /v1/* 动态 GVR API 与 /mcp
```

### 8. 按插件 ID 禁用指定插件

```bash
rena serve --storage disk --dir ./rena-world-data --port 3080 \
  --disable-plugin rena.compat.fuseki
# 可多次传入 --disable-plugin <ID>；用 curl -s http://127.0.0.1:3080/v1/plugins 查看实际生效插件
```

## 附：非 serve 子命令

`rena load <file> [--dataset <NAME>]`——导入 Turtle 文件到指定 dataset 并打印统计 JSON（`--dataset` 缺省 `default`）。

`rena restore --backup <x.rnbk> --dir <目录> [--txid N]`：从 `.rnbk` 备份文件离线恢复到新目录。`--txid N` = PITR 目标点（增量段回放恰含事务 txid ≤ N，> N 丢弃；缺省 = 备份点全量）。恢复产物 = 标准单机 dataset 目录，可被 `serve --dir` 直接消费。

`rena migrate --from <v4/v5/v6/v7目录> --to <Absent v8目录> [--from-quiesced-cluster]`：离线磁盘格式迁移（单机 `v4`/`v5`/`v6`/`v7` → `fmt v8`，或配合 `--from-quiesced-cluster` 将已停写 `v6`/`v7` 集群单节点目录迁至 `v8` 集群格式）。目标目录必须完全不存在（空目录也拒）。源目录以只读方式打开、绝不就地升级；自 `0.10.4`（`#87`）起，superblock 计数为 0 的缺失伴随文件及空库缺失 `nodes.dat`/`str_store.dat` 均安全容错，并同时透出 `v7`/`v6`/`v5`/`v4` 真实诊断原因；`v4`/`v5` 迁移保留 `inventoryComplete=false`（历史空图不可追造，完整 `/export` 返回 501），`v6`/`v7 → v8` 与停写集群迁移保留 `inventoryComplete=true`。回滚 = 旧二进制 + 原目录。详情见 [物理 dataset 传输与迁移](howto/physical-dataset-transport.md)。

`rena bulk-load --dir <ABSENT_OR_EMPTY_DIR> --input <PATH>... [--format auto|nt|nq|ttl|trig] [--tenant U32] [--memory-budget-mb USIZE] [--threads USIZE] [--inline-scalars on|off] [--ifa on|off] [--verify none|fast|full] [--temp-dir PATH]`：Issue `#195` / `#214` 离线有界内存并发批量装载器，从 `.nt`/`.nq`/`.ttl`/`.trig` 直接构建可自检 `fmt v8` 数据集目录；预算 `< 64 MiB` 或目标目录已有库文件时 Fail-Closed 拒载，支持跨挂载点 `--temp-dir`（仅承载中间溢写文件，最终冷段 staging `.tmp` 固定置于 `--dir` 挂载点防 `EXDEV`），stdout JSON 新增 13 项 `phase_timings` 毫秒字段（并行三路重叠下 `dict_nodes_ms`/`dict_rdic_ms`/`dict_lookup_ms` 各自独立计时）；环境变量由 `RENA_DATA_DIR` / `RENA_TENANT` / `RENA_BULK_LOAD_MEMORY_MB` / `RENA_BULK_LOAD_THREADS` / `RENA_BULK_LOAD_VERIFY` 控制，具体参数表见 [cli-reference.md](cli-reference.md#bulk-load)。

`rena init [PACK] [--dir <DIR>] [--force]`：初始化 Zero-IRI 世界示例目录（`narrative` / `supply-chain`）与 5 分钟快速引导（`DEC-002`）。

<!--
覆盖核对（v0.12.0 / #229）：本文档覆盖当前 `rena serve --help` 全部 69 个配置选项（不含 `-h, --help`）：
基础与存储/装载/安全与主体分类及 RLS/集群/备份/护栏与内存治理/推理与向量缓存/日志/流/OAG 等 62 项（--load/--port/--storage/--dir/--load-root/--dataset-name/--union-default-graph/--union-default-graph-dynamic/--auth/--auth-file/--auth-principal/--auth-markings/--acl-file/--rate-limit/--rate-limit-burst/--tls-cert/--tls-key/--max-datasets/--actions-file/--oag-tools-file/--embedding-provider/--scorer-provider/--reasoning/--score-cache/--score-cache-ttl-secs/--score-cache-entries/--hnsw-cache-max-entries/--hnsw-cache-max-mb/--dict-cache-max-mb/--page-cache-max-mb/--storage-ifa/--storage-cold-tier/--cold-read-mode/--storage-verify-on-open/--cold-freeze-threshold/--cold-cache-max-mb/--dict-forward-cache-max-mb/--dict-str-index-cache-max-mb/--dict-freeze-threshold/--aux-cache-max-mb/--global-query-memory-mb/--memory-budget-mb/--wal-checkpoint-mb/--ifa-cache-max-mb/--rdf12-cache-max-mb/--rdf12-freeze-threshold/--slow-query-ms/--max-query-ms/--max-query-records/--max-query-memory-mb/--gsp-max-body-mb/--cluster-init/--cluster-node-id/--cluster-peer/--cluster-secret/--backup-dir/--agent-permissions/--mcp-allowed-hosts/--stream-kafka/--vector-field/--service-allowed-host/--action-webhook-allowed-host）；
Web UI、插件与 Living Ontology 配额 GC 7 项（--ui-public-origin/--compat-fuseki/--disable-plugin/--max-branches-per-dataset/--max-active-proposals-per-branch/--max-causal-payload-bytes/--gc-interval-secs）。
-->
