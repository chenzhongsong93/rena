# rena CLI 参考（v0.12.0）

> **真源指针**：子命令清单与 `rena --help` 实测逐字一致（`doc-smoke` 对拍锁）。`serve` 全量 **69 项参数**与完整环境变量附录详见 [configuration.md](configuration.md)。
>
> 自 `WP-P3-3`（`DEC-006 ③` & `DEC-018`）起，原外置 PySD 执行器服务已退场，连续动力学由 `rena serve` 内置 ON-HDS 内核（RK4 / RK45）原生承载；离线 `tools/rena-sd` 收缩为纯 Python XMILE 1.0 格式桥（`python -m rena_sd validate|export`），详见 [ON-HDS 动力学与 XMILE 桥接教程](howto/system-dynamics.md)。

## 总形态

```
rena <COMMAND> [--help] [--version]
```

| 子命令 | 用途 | 详见 |
|---|---|---|
| `serve` | 启动统一服务端 HTTP/MCP 服务（可选加载 Turtle 数据与裁剪插件） | [configuration.md](configuration.md)（全参数表） |
| `load` | 导入数据到 dataset（解析并打印统计 JSON；批量事务/落盘归服务端装载面） | 下文 |
| `restore` | 从备份恢复（离线 PITR——`.rnbk` 封套 → 标准单机 dataset 目录） | 下文 + [backup-pitr 教程](howto/backup-pitr.md) |
| `migrate` | `v4` / `v5` / `v6` / `v7` → `v8` 显式离线只读复制迁移（含 `--from-quiesced-cluster` 停写 `v6`/`v7` 集群迁移到 `v8`） | 下文 |
| `bulk-load` | 离线有界内存极速外部归并装载（直接生成可自检 `fmt v8` 数据集目录） | 下文 |
| `init` | 初始化 Zero-IRI 世界示例目录与 5 分钟快速引导（`narrative` / `supply-chain`） | 下文 |
| `help` | 打印帮助 | — |

## serve（速览）

```bash
rena serve --storage disk --dir ./data --dataset-name default --port 3030
```

参数分十类（全表 69 项见 [configuration.md](configuration.md)）：基础连接与存储 / 数据集与装载 / 认证、主体分类与安全 / 集群高可用 / 备份与恢复 / 资源护栏与内存治理 / 推理与向量缓存 / 观测、流与 OAG 扩展 / Agent、MCP 与控制台 / Living Ontology 因果分支配额与 GC。常用组合：

```bash
# 纯统一网关 + ON-HDS 因果引擎（卸载 Fuseki 兼容端点）
rena serve --storage disk --dir ./rena-world-data --port 3080 --compat-fuseki=false

# 按插件 ID 精细禁用特定插件（可重复指定）
rena serve --storage disk --dir ./rena-world-data --port 3080 --disable-plugin rena.compat.fuseki

# 开启 auth-file + DEC-016 主体分类夹紧 + 因果分支配额
rena serve --storage disk --dir ./rena-world-data --port 3080 \
  --auth-file ./auth.txt --acl-file ./acl.txt \
  --auth-principal "default:ops=system_admin:admin" \
  --auth-principal "default:writer=human_author:author" \
  --max-branches-per-dataset 64 --max-active-proposals-per-branch 256 --gc-interval-secs 60

# 高可用集群 3 节点（另两节点改 node-id/peer）
rena serve --storage disk --dir ./n1 --dataset-name default --port 3031 \
  --cluster-init "1,2,3" --cluster-node-id 1 \
  --cluster-peer "2=http://n2:3030" --cluster-peer "3=http://n3:3030" \
  --cluster-secret "<共享密钥>"

# Kafka 流摄入 + MCP Host 白名单 + Agent 权限
rena serve --storage disk --dir ./data --port 3030 \
  --stream-kafka "orders=kafka:9092/orders?format=ntriples&batch=50" \
  --mcp-allowed-hosts "example.com" \
  --agent-permissions ./agent-permissions.ttl
```

## load

```bash
rena load <FILE> [--dataset <DATASET>]
```

| 参数 | 形态 | 默认 | 说明 |
|---|---|---|---|
| `<FILE>` | Turtle 文件路径（必填） | — | 解析并打印统计 JSON |
| `--dataset <DATASET>` | dataset 名 | `default` | 目标 dataset 名 |

> 定位注记：`load` 适合离线解析校验与统计打印；**服务端装载面**（GSP/`--load`/bulk-insert，七格式 + 事务 + 落盘）是生产装载路径——见 [api-reference §4](api-reference.md)。

## restore

```bash
rena restore --backup <BACKUP> --dir <DIR> [--txid <TXID>]
```

| 参数 | 形态 | 默认 | 说明 |
|---|---|---|---|
| `--backup <BACKUP>` | `.rnbk` 文件路径（backup 端点产物） | 必填 | RNBK 封套（快照体 + 增量段） |
| `--dir <DIR>` | 目标目录 | 必填 | 应为空/新目录；产物 = 标准单机 dataset 目录（可直接 `serve --dir` 起服务） |
| `--txid <TXID>` | 事务 txid 上界 | 备份点全量 | PITR 恢复点：≤T 落、>T 丢弃；不可超过备份点 |

```bash
# 全量恢复 + 起服务
rena restore --backup /backups/ds-20260907.rnbk --dir ./restored
rena serve --storage disk --dir ./restored --port 3030

# 时点恢复（只要 T=42 之前的事务）
rena restore --backup /backups/ds-20260907.rnbk --dir ./restored --txid 42
```

## migrate

```bash
rena migrate --from <EXISTING_V4_TO_V7_DIR> --to <ABSENT_V8_DIR> [--from-quiesced-cluster] [--include-dynamic-datasets]
```

源必须为存在的 `v4`/`v5`/`v6`/`v7` Rena 数据目录（或配合 `--from-quiesced-cluster --include-dynamic-datasets` 指向含 `<name>/{superblock.dat, raft/}` 的集群节点根容器）；目标目录必须完全不存在，空目录及任何与源目录重叠或包含的路径也拒。源目录及内部核心文件禁止使用符号链接（Fail-Closed）；源以只读方式打开，永不写入或修改；任一子库校验或搬迁失败将原子清理全部新建目标祖先目录不留残余。请在离线维护窗口执行：

- 默认单机模式（支持 `v4`/`v5`/`v6`/`v7` → `v8`，拒绝含 `raft/` 的集群目录直接复制）；若源根目录下存在未迁移动态子库，向 `stderr` 打印告警并在 JSON 中输出 `"skippedDynamicDatasets"`；
- `--include-dynamic-datasets`（别名 `--recursive`）：随根库一并迁出全部一级动态子库至 `<to>/<name>`，保留各自 `rena-dataset.json`（含 `unionDefaultGraph` 与 `deleted: true` 删库墓碑），并在 JSON 中输出 `layout`、`includeDynamicDatasets`、`dynamicDatasets[]`（`name`/`from`/`to`/`sourceFormat`/`targetFormat`/`quads`/`tripleTerms`/`parity`/`inventoryComplete`/`hasDynamicMeta`/`unionDefaultGraph`/`deleted`，集群模式另含 `committedTxid`）、`totalQuads`、`totalTripleTerms`、`allParity`；
- `--from-quiesced-cluster`：默认迁移已停写（quiesced）的 `v6`/`v7` 集群单组数据目录（含 `superblock.dat` 与 `raft/{hard.dat,raft.log}`）到 `v8` 集群格式；配合 `--include-dynamic-datasets` 支持迁移集群节点根容器下的全部数据集组，自动重放 `raft.log` 已提交增量并生成 `v8` 清单与压缩段（须全节点停机迁移后统一用 `v8` 二进制启动，`rena serve --cluster-init` 重启时将自动识别并初始化新 `v8` 动态集群子库）。

```bash
# 单机离线迁移（v4/v5 -> v8 保持 inventoryComplete=false；v6/v7 -> v8 为 true）
rena migrate --from /data/rena-v7 --to /data/rena-v8-copy
# 输出字段：from/to/sourceFormat/targetFormat=8/quads/tripleTerms/parity/inventoryComplete（若有跳过子库另含 skippedDynamicDatasets）
rena serve --storage disk --dir /data/rena-v8-copy --port 3045

# 单机根库 + 动态子库混合布局一次性迁出至 v8（保留 unionDefaultGraph 与 deleted 墓碑）
rena migrate --from /data/rena-v6-mixed --to /data/rena-v8-mixed --include-dynamic-datasets

# 已停写 v6/v7 集群单组目录迁移到 v8 集群格式
rena migrate --from /data/cluster-v7-node1/default --to /data/cluster-v8-default --from-quiesced-cluster

# 已停写 v6/v7 集群节点根容器（含 default 与全部动态组）整节点迁入 v8
rena migrate --from /data/cluster-v7-node1 --to /data/cluster-v8-node1 --from-quiesced-cluster --include-dynamic-datasets
```

迁移仅复制可恢复物理数据并对拍；`v4`/`v5` 迁移后保留 `inventoryComplete=false`（`parity=true` 不代表历史空图完整，完整 `/export` 返回 501，仍支持正常运行期建表、清空与写操作），`v6`/`v7 → v8` 与全新创建的 `fmt v8` 数据集均具备完整目录起点（`inventoryComplete=true`）。自 **`0.10.4`**（`#87`）起，`v4` 只读迁移对 superblock 页计为 `0` 的未初始化伴随文件（如 `gspo.dat`/`edge_page.dat` 等）以及空库缺失 `nodes.dat`/`str_store.dat` 的场景自动按空只读表容错处理（非空关键索引缺失仍 Fail-Closed 报错），且失败时同时输出 `v7`/`v6`/`v5`/`v4` 真实诊断原因，不再将 `v4` 损坏或缺失错误掩盖为 `"expected legacy v5 source"`。回滚使用原目录与对应旧版二进制，切勿把新 `v8` 目录交给旧版二进制读写。见 [物理 dataset 传输](howto/physical-dataset-transport.md)。

## bulk-load

```bash
rena bulk-load --dir <ABSENT_OR_EMPTY_DIR> --input <PATH>... \
  [--format auto|nt|nq|ttl|trig] [--tenant <U32>] [--memory-budget-mb <USIZE>] \
  [--threads <USIZE>] [--inline-scalars on|off] [--ifa on|off] \
  [--verify none|fast|full] [--temp-dir <PATH>]
```

使用 4 阶段有界内存并发解析与外部归并排序流水线，从 `.nt`/`.nq`/`.ttl`/`.trig`（含 RDF 1.2 triple term / reifier）离线构建完整可自检的 `fmt v8` 冷段数据目录，并向标准输出打印包含 `dir` / `tenant` / `input_quads` / `unique_default_triples` / `unique_named_quads` / `unique_dict_terms` / `named_graphs` / `triple_terms` / `elapsed_ms` / `dir_bytes` 以及 `"phase_timings"`（13 个毫秒字段：`ingest_ms`、`dict_emit_ms`、`dict_dedup_ms`、`dict_str_ms`、`dict_nodes_ms`、`dict_rdic_ms`、`dict_lookup_ms`、`index_emit_ms`、`index_reassemble_ms`、`index_merge_sort_ms`、`index_rcic_ms`、`index_finalize_ms`、`verify_ms`；Stage 2 三路并行重叠时 `dict_nodes_ms + dict_rdic_ms + dict_lookup_ms` 可能大于 `dict_emit_ms`）的 JSON 报告。

| 参数 | 形态 | 默认 | 说明 |
|---|---|---|---|
| `--dir <PATH>` | 目录路径 | env `RENA_DATA_DIR` | 目标 `v8` 数据目录（须不存在或为空；已有 `superblock.dat`/`spo.dat` 拒载） |
| `--input <PATH>...` | 文件路径（可重复） | 必填（>= 1 个） | 输入 RDF 文件路径 |
| `--format <FMT>` | `auto\|nt\|nq\|ttl\|trig` | `auto` | 输入语法（`auto` 按扩展名识别） |
| `--tenant <U32>` | 整数 | `1`（env `RENA_TENANT`） | 租户编号 |
| `--memory-budget-mb <USIZE>` | 整数（>= 64） | `1024`（env `RENA_BULK_LOAD_MEMORY_MB`） | 有界外部排序内存预算（MiB；`< 64` 立即拒载） |
| `--threads <USIZE>` | 整数 | `min(物理并发, 16)`（env `RENA_BULK_LOAD_THREADS`） | 并发解析与分片工作线程数 |
| `--inline-scalars <on\|off>` | `on\|off` | `on` | 启用/关闭规范标量内联 `TermId` 编码（随 `RMNF` 持久化） |
| `--ifa <on\|off>` | `on\|off` | `on` | 是否产出 `ColdDenseSubjects`（`.rds`）IFA 侧车（随 `RMNF` 持久化） |
| `--verify <MODE>` | `none\|fast\|full` | `fast`（env `RENA_BULK_LOAD_VERIFY`） | 装载完成后开库校验强度 |
| `--temp-dir <PATH>` | 目录路径 | 目标目录内临时子目录 | 外部排序中间溢写临时目录（结束自动清理；支持跨挂载点，`#214` 起最终冷段 staging `.tmp` 固定留在 `--dir` 挂载点以避免 `EXDEV`） |

```bash
rena bulk-load --dir ./data-100m --input ./world.nt --memory-budget-mb 1024 --verify full
rena serve --storage disk --dir ./data-100m --storage-verify-on-open full --port 3030
```

## init

```bash
rena init [PACK] [--dir <DIR>] [--force]
```

初始化 Zero-IRI 世界示例目录与 5 分钟快速引导（`DEC-002`），便于快速体验 ON-HDS 叙事与供应链场景。

| 参数 | 形态 | 默认 | 说明 |
|---|---|---|---|
| `[PACK]` | 位置参数（`narrative` \| `supply-chain`） | `narrative` | 示例世界模板包名 |
| `--dir <DIR>` | 目录路径 | `.` | 生成文件输出目录 |
| `[--force]` | 布尔 flag | `false` | 允许覆盖目标目录中已存在的文件 |

## 环境变量

> 完整对应 CLI 参数、默认值与 `VmRSS` 容器协同控制边界见 [configuration.md](configuration.md#参数传递形态与对外环境变量附录)。

| 变量 | 默认值 | 作用 |
|---|---|---|
| `RENA_DICT_CACHE_MAX_MB` | `64` | 磁盘词典字符串 CLOCK 热缓存上限（MiB，对应 `--dict-cache-max-mb`） |
| `RENA_PAGE_CACHE_MAX_MB` | `16` | 磁盘节点页 CLOCK 缓存上限（MiB，对应 `--page-cache-max-mb`） |
| `RENA_STORAGE_IFA` | `off` | 按需启停 IFA 邻接快照（`on\|off`，对应 `--storage-ifa`） |
| `RENA_STORAGE_COLD_TIER` | `on` | 启停存储冷热分层压缩引擎（`on\|off`，对应 `--storage-cold-tier`） |
| `RENA_COLD_READ_MODE` | `auto` | 冷压缩段只读区访问模式（`auto\|mmap\|paged\|in-memory`，对应 `--cold-read-mode`） |
| `RENA_COLD_FREEZE_THRESHOLD` | `250000` | 运行期触发增量 `minor_freeze` 的热插入阈值（条，对应 `--cold-freeze-threshold`） |
| `RENA_COLD_CACHE_MAX_MB` | `32` | `ColdRegion::Paged` 64 分片 4KB CLOCK 页缓存上限（MiB，对应 `--cold-cache-max-mb`） |
| `RENA_STORAGE_VERIFY_ON_OPEN` | `fast` | `#194` `v8` 打开期存储校验强度模式（`fast\|full`，对应 `--storage-verify-on-open`） |
| `RENA_DATA_DIR` | 无 | `#195` `rena bulk-load` 默认目标目录（对应 `--dir`） |
| `RENA_TENANT` | `1` | `#195` `rena bulk-load` 默认租户编号（对应 `--tenant`） |
| `RENA_BULK_LOAD_MEMORY_MB` | `1024` | `#195` `rena bulk-load` 有界内存预算（MiB，>= 64，对应 `--memory-budget-mb`） |
| `RENA_BULK_LOAD_THREADS` | `min(物理并发, 16)` | `#195` `rena bulk-load` 并发工作线程数（对应 `--threads`） |
| `RENA_BULK_LOAD_VERIFY` | `fast` | `#195` `rena bulk-load` 装载后校验模式（`none\|fast\|full`，对应 `--verify`） |
| `RENA_DICT_FORWARD_CACHE_MAX_MB` | `32` | `#191` `NodeStore::forward_cache` 64 分片 CLOCK 热缓存上限（MiB，`0` = 禁用并直穿冷段与热表，对应 `--dict-forward-cache-max-mb`） |
| `RENA_DICT_STR_INDEX_CACHE_MAX_MB` | `16` | `#191` `NodeStore::str_index_cache` 64 分片 CLOCK 热缓存上限（MiB，`0` = 禁用并直穿冷段与热表，对应 `--dict-str-index-cache-max-mb`） |
| `RENA_DICT_FREEZE_THRESHOLD` | `250000` | `#191` 运行期触发 `forward_hot + str_index_hot` 词典微冻结的阈值（条，`0` = 仅 `checkpoint` 冻结，对应 `--dict-freeze-threshold`） |
| `RENA_AUX_CACHE_MAX_MB` | `128` | `ec + stats + srl` 三表统一辅助缓存预算（MiB，对应 `--aux-cache-max-mb`） |
| `RENA_GLOBAL_QUERY_MEMORY_MB` | `2048` | 跨并发查询全局内存池预算（MiB，`0` 禁用，对应 `--global-query-memory-mb`） |
| `RENA_MEMORY_BUDGET_MB` | `0` | `#192` 进程级统一内存总预算控制器（MiB，`>= 64` 启用，`1..63` Fail-Fast，对应 `--memory-budget-mb`） |
| `RENA_WAL_CHECKPOINT_MB` | `1024` | `#192` WAL 累计字节触发自动检查点阈值（MiB，`0` 禁用，对应 `--wal-checkpoint-mb`） |
| `RENA_IFA_CACHE_MAX_MB` | `16` | `#192` `ColdDenseSubjects`（`RDS v1`）64 分片有界页缓存上限（MiB，对应 `--ifa-cache-max-mb`） |
| `RENA_RDF12_CACHE_MAX_MB` | `16` | `#192` RDF 1.2 `triple_term` 与 `.rtt`/`.rrx` 64 分片有界页缓存上限（MiB，对应 `--rdf12-cache-max-mb`） |
| `RENA_RDF12_FREEZE_THRESHOLD` | `250000` | `#192` 运行期触发 `tt_hot` 增量冻结至 `.rtt` 的阈值（条，`0` = 仅 `checkpoint` 冻结，对应 `--rdf12-freeze-threshold`） |
| `RENA_HNSW_CACHE_MAX_ENTRIES` | `64` | 跨库/图/字段 `hnsw_cache` 最大条目数（对应 `--hnsw-cache-max-entries`） |
| `RENA_HNSW_CACHE_MAX_MB` | `512` | 跨库/图/字段 `hnsw_cache` 估算内存上限（MiB，对应 `--hnsw-cache-max-mb`） |
| `RENA_LOAD_ROOTS` | 空（全拒） | 以 `;` 分隔的 `/update` `LOAD` 本地路径白名单根目录（与 `--load-root` 合并生效） |
| `RENA_PROVIDER_KEY_{NAME}` | 无 | embedding/scorer provider 的 API key 注入通道（如 `--embedding-provider openai=...` → `RENA_PROVIDER_KEY_OPENAI`）。key 不进 CLI 参数、不进日志、不进 HTTP 响应 |
| `_RJEM_MALLOC_CONF` | `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:1000` | Linux 默认内置 `jemalloc 5.4` 分配器运行参数覆写 |
| `NO_PROXY` / `no_proxy` | 宿主机默认 | 含 `127.0.0.1,localhost` 时本机回环请求绕过系统代理 |

## 退出语义

- `serve`/`restore`/`load`/`migrate`/`bulk-load`/`init` 任一启动前置失败（目录格式代次不匹配、双槽 superblock 损坏、插件禁用与配置冲突、配额边界非法、定义文件解析失败、参数互斥冲突等）= **fail-fast 非零退出**，不静默降级。
- `restore`、`migrate` 与 `bulk-load` 在已有目标目录非空/已有数据时 fail-closed 非零退出且既有目录零破坏。
