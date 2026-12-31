# rena 运维手册（v0.12.0）

> **真源指针**：统一网关与 MCP 契约见 [统一 API 与 MCP 网关标准](../02-design/api/rena-api-standard.md)；公开 HTTP 与兼容层接口参考见 [api-reference.md](api-reference.md)。
>
> 本文面向负责部署与维护 **`rena`** 实例的运维人员，涵盖进程生命周期、统一网关监控、持久化与恢复、在线备份与 PITR、性能护栏、故障排查及 `fmt v8` 存储升级。

---

## 1. 生命周期管理

### 1.1 启动

从本地容器镜像启动：

```bash
docker run -d --name rena \
  -p 3030:3045 \
  -v rena-data:/data \
  quay.io/xingdongweitu/rena:0.12.0 \
  serve --storage disk --dir /data --port 3045 --dataset-name default
```

裸二进制启动（disk 引擎须配 `--dir`，memory 引擎数据不落盘）：

```bash
rena serve --port 3030 --storage disk --dir ./prod-data --dataset-name default

# 纯统一网关模式（卸载 Fuseki 兼容端点，仅开放 /v1/* 与 /mcp）：
rena serve --port 3080 --storage disk --dir ./prod-data --compat-fuseki=false
```

> 常用启动参数：`--port`（默认 3030）、`--storage memory|disk`、`--dir`（disk 必填）、`--dataset-name`（默认 `default`）、`--memory-budget-mb`（统一进程内存总预算）、`--auth USER:PASS` / `--auth-file` / `--auth-principal` / `--acl-file`（argon2id + 主体夹紧 + per-dataset ACL）、`--tls-cert` / `--tls-key`、`--rate-limit` / `--rate-limit-burst`、`--hnsw-cache-max-entries` / `--hnsw-cache-max-mb`、`--compat-fuseki`、`--disable-plugin`、`--max-branches-per-dataset` / `--max-active-proposals-per-branch` / `--max-causal-payload-bytes` / `--gc-interval-secs`。完整 69 项参数见 [配置参考](configuration.md) 或 `rena serve --help`。

启动成功后，**排障第一入口是启动配置摘要日志**（INFO 级，记录实际生效的端口、引擎、数据集、插件加载情况与护栏参数）——先核对摘要与预期配置是否一致，再排查业务请求日志。

### 1.2 就绪探针：「进程活」vs「数据就绪」

rena 提供语义清晰的探活与网关控制面端点，容器编排（K8s liveness/readiness、Docker healthcheck）应按用途选用：

| 端点 | 所属层 | 语义与返回 |
|---|---|---|
| `GET /v1/health` | 统一网关（always-on） | **统一网关进程活**——返回网关健康状态（Basic auth 下豁免） |
| `GET /v1/plugins` | 统一网关（always-on） | **插件注册清单**——核对 `Capability`/`Extension`/`Compat` 挂载与裁剪结果 |
| `GET /$/ping`、`GET /$/health`、`GET /dataset/$/ping` | `rena.compat.fuseki` | **兼容层进程活**——返回 `{"status":"ok"}`（Basic auth 下豁免） |
| `GET /$/ready` | `rena.compat.fuseki` | **数据就绪**——确认全部 dataset 已装载且可服务：`{"ready":true,"datasets":2}`；未就绪 503 |

> 注：若启用 Basic auth，探活豁免面为 `/v1/health`、`/$/health`、`/$/ping`、`/dataset/$/ping`；`/$/ready` 与管理端点受认证保护，编排探活请使用 `/v1/health` 或 `/$/ping`。

### 1.3 优雅关停

向进程发送 **SIGTERM**（或 Ctrl-C，容器 `docker stop` 即 SIGTERM）触发优雅关停：

1. 停止接收新请求，等待在飞请求收尾（Docker 默认 10s 宽限内）；
2. 退出前对**全体 dataset 收尾 checkpoint**（数据落盘 + WAL 截断；单库失败仅告警不阻断退出）；
3. 若宽限超限被 SIGKILL 强杀，残余未落盘提交由 **60s 周期 checkpoint 兜底**（见 §2），重启后经 WAL 重放恢复。

### 1.4 动态建库与删库（兼容层数据集管理）

```bash
# 建库（dbType 仅接受 rena 自有引擎名）
curl -X POST 'http://127.0.0.1:3030/$/datasets?dbName=project-42&dbType=rena-disk'
# → 200 {"dbType":"rena-disk","name":"project-42"}

# 列库
curl -s http://127.0.0.1:3030/$/datasets
# → {"datasets":["default","test"]}

# 删库（注册摘除；disk 引擎数据目录保留，同名重建即恢复数据）
curl -X DELETE 'http://127.0.0.1:3030/$/datasets?dbName=project-42'
# → 200 {"deleted":"project-42"}
```

要点：

- `dbType` 取值 **`rena-mem`（内存引擎）/ `rena-disk`（磁盘引擎）**（兼容旧值 `mem|tdb2` 一律 400 拒收）；
- **单进程单引擎**：`dbType` 必须与进程 `--storage` 一致，否则 400；
- 库名白名单 `^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$`（拒路径穿越）；重名 409；删除后若旧实例仍被在飞请求持有，同名重建也返回 409；配置 `--max-datasets N` 后超配额建库返回 429；
- 动态 disk 库落在 `--dir` 下按库名建子目录，**重启后自动重注册恢复**，缺省 `unionDefaultGraph` 继承 `--union-default-graph-dynamic`。

---

## 2. 持久化与恢复（disk 引擎）

### 2.1 WAL + checkpoint 机制

`disk` 引擎（`DiskDataset`，格式 `fmt v8`）采用 **WAL（预写日志）+ MVCC + 周期 checkpoint**：

- 每次提交先写 WAL 再生效——崩溃后重启自动 **WAL 重放**恢复未 checkpoint 的提交；
- **周期 checkpoint：每 60s** 一轮（后台任务，内存引擎为 no-op 零开销）；
- **WAL 积压阈值 checkpoint：未 checkpoint 提交数 ≥ 2,000 自动触发**（写路径尾部，覆盖 update 与 GSP 写动词），防止写密集窗口内 WAL 积压导致重放时间随写量线性增长。

### 2.2 崩溃恢复与双槽 superblock 守卫

- 重启后**自动**执行 WAL 重放与动态库恢复（百万级三元组重启恢复约 ~4s），容器销毁重建（卷保留）同样自动恢复；
- **双槽 superblock 校验**：若 superblock 两个槽均 CRC 损坏，版本、租户及历史完整性无法验证，进程 fail-closed 明确拒绝启动并保留原文件——请从已验证的备份恢复到新目录；若仅一槽损坏，有效槽按既有流程恢复。

### 2.3 compact 端点

主动整理存储（合并落盘、清理 WAL 尾部）：

```bash
curl -X POST http://127.0.0.1:3030/$/datasets/default/compact
# → 200 {"compacted":"default"}
```

内存引擎上为 no-op。建议低峰期执行；compact 后装载与查询性能不退化。

---

## 3. 备份与恢复（PITR）

冷备步骤（适用无在线备份窗口场景）：
1. 优雅停服（触发收尾 checkpoint，见 §1.3）；
2. 完整复制 `--dir` 数据目录（或对容器卷做快照）；
3. 重启实例。

> 小规模导出也可用 `GET /dataset/{ds}/export`（`rena-physical-dataset/1`）或 SPARQL/GSP；**切勿**在进程运行中直接拷贝 `--dir` 目录，WAL 与页文件可能处于不一致中间态。

### 3.1 在线备份

在线快照备份**不停服**（checkpoint 影子写 + WAL/raft 增量段拷贝），按 dataset 触发：

**第一步：启动时配置备份目录**（`--backup-dir`，未配置则备份端点 503 拒绝）：

```bash
rena serve --storage disk --dir /data/rena --backup-dir /backups/rena
```

**第二步：调用备份端点**（Admin 档——启用 auth/ACL 后须管理权限）：

```bash
curl -X POST 'http://127.0.0.1:3030/$/datasets/default/backup?to=backup-20260903.rnbk'
# → 200，响应 JSON 记录备份点信息（maxTxid = PITR 时间锚）：
#   {"dataset":"default","file":"backup-20260903.rnbk","maxTxid":42}
```

要点：

- `to=` 参数**仅接受文件名**（白名单 `[A-Za-z0-9._-]`、长度 ≤128，落 `--backup-dir` 目录内）；
- 备份单位 = 单 dataset（`.rnbk` 单文件自包含快照体 + 增量段）；
- **集群备份必须在 leader 执行**（非 leader 返回 `409 NotLeader` 带 leader hint）；
- 备份期间写入不受阻断（备份点之后的事务进入增量段）。

### 3.2 恢复与 PITR

恢复是**离线 CLI 操作**，恢复产物为**标准单机 dataset 目录**（可直接由 `rena serve --dir` 消费）：

```bash
# 全量恢复（恢复到备份点状态；--dir 指向全新空目录）
rena restore --backup /backups/rena/backup-20260903.rnbk --dir /data/rena-restored

# PITR：恢复到备份点之后的任意事务时点 T
rena restore --backup /backups/rena/backup-20260903.rnbk --dir /data/rena-restored --txid 57
```

**txid 语义**：`txid` 为全局单调递增提交序号。`--txid T` 回放恰含 `txid ≤ T` 的全部事务（`> T` 丢弃）；`T > max_txid` 明确拒绝（fail-closed）；缺省恢复至封套头 `max_txid`。完成后直接启动实例：

```bash
rena serve --storage disk --dir /data/rena-restored --dataset-name default
```

### 3.3 灾难恢复剧本：集群→单机降级

3 节点集群多数派永久丢失时的降级路径：

1. **故障前**：集群各节点启动时配置 `--backup-dir`；
2. **日常备份**：在 leader 上执行 `POST /$/datasets/{ds}/backup?to=...`；
3. **取回备份**：从 leader 备份卷提取最新 `.rnbk` 文件；
4. **单机恢复**：`rena restore --backup <备份文件> --dir <新目录>`（raft 增量段自动转写为单机 WAL 流）；
5. **单机起服**：`rena serve --storage disk --dir <恢复目录> --dataset-name <ds>`。

### 3.4 备份边界

- 每次备份均为自包含单文件（快照体 + 增量段），无多级差分链；
- 备份文件为原始封套字节，不内置压缩、加密或对象存储直传；
- 恢复仅针对全新离线目录，不提供覆盖运行实例的在线 restore 端点；
- 备份单位为单 dataset，不做跨 dataset 分布式一致性快照。

---

## 4. 监控

### 4.1 Prometheus 指标

`GET /$/metrics`（Prometheus 文本格式），主要指标族：

| 指标族 | 含义 |
|---|---|
| `rena_http_requests_total{endpoint,status_class}` | HTTP 请求计数（按端点/状态码类） |
| `rena_query_total` | SPARQL 查询计数 |
| `rena_query_duration_seconds`（histogram） | 查询耗时分布 |
| `rena_update_requests_total` | SPARQL update 计数 |
| `rena_gsp_operations_total` | GSP 图存储操作计数 |
| `rena_shacl_validations_total` | SHACL 校验计数 |

配置神经-符号 provider 时另有 `rena_neurosym_calls_total` / `rena_neurosym_latency_ms`（仅统计真实外部 scorer 调用，纯缓存命中不误计；缓存命中率另见 `EXPLAIN ANALYZE` 的 `score_calls[].cache`）。

### 4.2 日志

- **慢查询 WARN**：`--slow-query-ms`（默认 `5000`，`0` = 关）——超阈值记录查询摘要与耗时；
- **启动配置摘要**（INFO）：进程实际生效的关键配置与插件列表，排障第一入口；
- 5xx 错误统一 ERROR 收口并在响应体附带 `traceId=`，可按 traceId 关联日志；
- 安全事件（401/403/429）记 WARN 级，建库/删库记 INFO 级。

---

## 5. 性能护栏与调优

### 5.1 查询三重护栏

| 护栏 | CLI 参数 | 语义 | 超限行为 |
|---|---|---|---|
| 墙钟 | `--max-query-ms`（默认 `0` = 引擎缺省 60s） | 查询墙钟上限，入口起计 | 400 + 明确超限终止文案 |
| 行配额 | `--max-query-records`（默认 `0` = 2000 万行） | 单查询物化行数上限 | 400 + 明确超限终止文案 |
| 内存估算配额 | `--max-query-memory-mb`（默认 `0` = 关） | 按 `行数 × 200B` 估算并取与 `--max-query-records` 的最小值 | 400 + 明确超限终止文案 |

另内置：客户端断连即取消（ResourceLimit）、EXISTS 求值预算（200,000 次）与解析深度预算（模式深度 10,000 / 表达式 128）。

### 5.2 并发写语义

**单写者串行化**：并发 UPDATE 采用乐观并发验证 + 持门重物化，对齐 Jena 事务串行化语义——同一主体的并发读改写不会发生丢失更新。

### 5.3 调优建议

- 大批量装载使用 `disk` 引擎，装载完成后可执行 `compact`；
- 高基数连接场景内置统计驱动优化器与 WCOJ 环形连接；排查执行计划可使用 `?explain=true` 与 `?explain=true&analyze=true`；
- **时态查询（Event Calculus）**：fluent 区间索引在查询期按需构建并跨查询缓存（写路径零开销，数据变动自动失效重建）；
- **自演化多候选**：`oag:confidence` 加性写入多候选，定期使用冲突检测模板审查并清理历史低置信候选；
- **内存引擎索引**：`rena-mem` 内置谓语/宾语反向索引，宾语常量绑定与谓语扫描可达毫秒级（嵌入式 `rena-wasm` 同源受益）。

---

## 6. 故障排查表

| 症状 | 可能原因 | 处置 |
|---|---|---|
| 启动失败：端口占用 | 3030（或 `--port`）被占 | 更换 `--port` 或释放占用进程 |
| 启动失败：disk 目录被拒开 | 磁盘目录格式为旧 `v4`/`v5`/`v6`/`v7`（或更旧/superblock 损坏） | 保留原目录：若为 `v4`/`v5`/`v6`/`v7` 使用 `rena migrate` 离线迁移到新目录；若双槽均损坏则从备份恢复 |
| 全部端点 401 | 启用认证且未带凭证或凭证错 | 带上 `Authorization: Basic ...`；可用 `/v1/health`、`/$/health` 区分进程状态与认证拦截 |
| 403 | ACL 未匹配或 `LOAD` 路径越白名单 | 核对 `--acl-file`；本地 `LOAD` 文件须位于 `--load-root` 内 |
| 429 | 触发速率限制、`--max-datasets` 或因果分支/活跃提案配额（`64`/`256`） | 按 `Retry-After` 退避、调高 `--max-*` 或执行 `POST /branches/gc` 清理过期提案 |
| 413 | body 超限（SPARQL/GSP/SHACL/bulk 或 `--max-causal-payload-bytes` 默认 2 MiB） | 拆分写入或调高 `--gsp-max-body-mb` / `--max-causal-payload-bytes` |
| 422（因果写入） | SHACL `:schema v2` 校验违例或 `FocusBudgetHook` 拦截孤儿/超预算写入 | 通过 `HumanAuthor` / `TrustedPlatformProxy`+`on_behalf_of` 提交或申请 `SpotlightLease` |
| 查询 400 提示超限/取消 | 触发三重护栏或解析深度预算 | 加 `LIMIT`/收窄模式，或放宽 `--max-query-*` |
| `/dataset/*` 404 但 `/v1/*` 正常 | 启动参数传了 `--compat-fuseki=false` 或 `--disable-plugin rena.compat.fuseki` | 移除关闭标记以恢复 Fuseki 兼容层 |
| `export` 返回 501 | 目标目录来自 `v4`/`v5` 迁移（`inventoryComplete=false`）或内存后端 | 历史空图无法追造；`v6`/`v7` → `v8` 迁移及全新 `fmt v8` disk 数据集支持完整物理导出 |

通用排障顺序：`/v1/health` & `/v1/plugins` → `/$/ping` & `/$/ready` → 启动配置摘要日志 → 慢查询 / ERROR 日志（带 `traceId`） → `/$/metrics`。

---

## 7. 升级与存储迁移（`fmt v8`）

当前版本持久化目录使用 **`fmt v8`** 格式（冷热分层退盘 `RCIC/RDIC/RDS/RTT/RRX/CDLT`、Linux 默认内置 `tikv-jemallocator` 无需 `MALLOC_ARENA_MAX` 调参）。

- **从 `v4` / `v5` / `v6` / `v7` 旧库升级**：必须停写旧实例，使用 `rena migrate --from <存在的旧目录> --to <完全不存在的新目录>` 显式只读复制迁移（停写集群配合 `--from-quiesced-cluster [--include-dynamic-datasets]`）；原目录与旧二进制保留作回滚点，新旧二进制与跨版本 Raft 节点不可混用。
- **迁移目录与新建 `fmt v8` 差异**：`v4`/`v5` 迁移后 `inventoryComplete` 保持 `false`（完整 `/export` 返回 501）；`v6`/`v7` → `v8` 迁移与新建 `fmt v8` 目录具备 `inventoryComplete=true` 并支持完整空图目录与物理快照导出。详见 [CLI 参考](cli-reference.md) 与 [物理 dataset 传输与迁移](howto/physical-dataset-transport.md)。
- **fmt `v3` 及更早目录**：`rena migrate` 不直接支持；请使用原版本导出全部图数据后，重新导入全新 `v8` 实例并核对图清单与计数。
- **`dbType` 兼容性**：动态建库仅接受 `rena-mem` / `rena-disk`（`mem`/`tdb2` 报 400）；GSP 命名图首次写入返回 `201`，已存在覆盖/追加返回 `200`。

## 7A. 在线本体升级

「多版本并发升级」运维四步（零停机——迁移单事务终写，并发读只见旧态或新态）：

1. **装载新版本本体**：GSP 装载本体图（命名图 `?graph=<IRI>`）。
2. **注册版本**：`POST /dataset/{ds}/ontology/versions?graph=<IRI>&versionInfo=<v>`——registry 登记（`makeCurrent=false` 先挂非现役）；同 graph 重注册为 upsert。
3. **dryRun 探路**：`POST /dataset/{ds}/migration` `{"script":..., "dryRun":true, "shapesGraph":...}`——影子态试算（净增/净删 + SHACL 门）零副作用。
4. **执行迁移**：去掉 `dryRun` 并指定 `"makeCurrent":"<新版本图 IRI>"`——影子物化 → SHACL 门 → 净编辑集 → 单事务终写（数据 + current 原子翻转 + 审计 `MigrationRecord` 同事务）；任一失败零残留。

配套面：钉扎读（`POST /pins` + `?version=<ticketId>` 查询——冻结快照可复演升级前态；上限 128，用后 `DELETE /pins/{id}` 释放）；会话跨重启 `resume`（`POST /agent/sessions/{sid}/resume`）。

护栏与边界：迁移 `ops ≤ 1024` / 影子 `≤ 2M` quads（超界 422）；SHACL 门只校验默认图；启用 `--reasoning` 时在同一事务内完成物化与 `DerivedState` 发布；回滚通过反向迁移脚本与 `makeCurrent` 翻转实现。

---

## 附：运维相关端点一览

| 方法 | 路径 | 用途 |
|---|---|---|
| `GET` | `/v1/health`、`/v1/plugins`、`/v1/openapi.json`、`/v1/api` | 统一网关探活、插件发现、OpenAPI 3.1.0 与 GVR API 发现（`/v1/health` auth 豁免） |
| `GET` | `/$/ping`、`/$/health`、`/dataset/$/ping` | 兼容层进程探活（auth 豁免） |
| `GET` | `/$/ready` | 数据就绪探活 |
| `GET` | `/$/server` | 服务版本（`0.12.0`）与数据集列表 |
| `GET` | `/$/metrics` | Prometheus 指标 |
| `GET/POST/DELETE` | `/$/datasets` | 列库 / 动态建库 / 删库（别名 `/dataset/$/datasets`） |
| `GET` | `/dataset/{ds}/version`、`/dataset/{ds}/pins`（POST/GET/DELETE） | 版本坐标 + 快照钉扎 |
| `GET/POST` | `/dataset/{ds}/ontology/versions` | 本体版本注册表 |
| `POST` | `/dataset/{ds}/migration` | 在线迁移执行器（Admin 档） |
| `POST` | `/dataset/{ds}/agent/sessions/{sid}/resume` | 会话跨重启重钉与 drift 报告 |
| `POST` | `/$/datasets/{ds}/compact` | 存储整理 |
| `POST` | `/$/datasets/{ds}/backup?to=<文件名>` | 在线快照备份（Admin 档；未配 `--backup-dir` 503；集群限 leader） |

---

## Living Ontology 因果分支配额与垃圾回收（GC）运维

`causal/v1/branches` 的资源默认配额（均可通过 CLI 与运行期 `GET|PUT /v1/api/causal/v1/datasets/{ds}/branches/quota` 管理）：

- **每 Dataset 最大活跃分支数**：`--max-branches-per-dataset`（默认 `64`），超限拒绝并返回 `429`；
- **每分支最大活跃提案数**（`draft | verified | rehearsed | approved`）：`--max-active-proposals-per-branch`（默认 `256`），超限返回 `429`；
- **单次因果载荷上限**：`--max-causal-payload-bytes`（默认 `2 MiB` = `2097152`），超限返回 `413`；
- **确定性提案 GC**：配置 `--gc-interval-secs > 0` 可后台定期清理过期提案，也可按需调用 `POST /v1/api/causal/v1/datasets/{ds}/branches/gc`（全库）或 `POST .../branches/{branch}/gc`（单分支）或 MCP `world_dataset(action="gc")` 执行确定性过期/废弃清理。原旧版 PySD `/sd/*` 运维接口已于 `v0.10.4` 正式下线（返回 `404`）。
