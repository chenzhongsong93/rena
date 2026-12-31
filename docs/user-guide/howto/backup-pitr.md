# 实现在线备份与时点恢复（PITR）

> 本教程演示 rena 的备份恢复全流程：`--backup-dir` 启用
> 在线备份 → `POST /$/datasets/{ds}/backup?to=` 打 `.rnbk` 快照（**不停服**，
> 响应 `maxTxid` 即 PITR 时间锚）→ `rena restore --backup --dir [--txid]`
> 离线恢复到全新目录 → 恢复产物直接 `serve`。含集群 → 单机灾难恢复形态。适用
> 版本 **v0.10.5**。
>
> 深入：[operations.md §3 备份与恢复](../operations.md#3-备份与恢复pitr) ·
> [api-reference §1](../api-reference.md#1-端点速查表) ·
> [统一 API 网关标准](../../02-design/api/rena-api-standard.md)

## 你将构建/达成

- 一个带备份目录的单机实例（宿主 3105）；
- 两次在线备份（写负载期间执行，服务不中断），拿到两个 `maxTxid` 时间锚；
- **全量恢复**（恢复到备份点）与 **PITR**（`--txid` 恢复到备份点之后的任意事务
  时点 T）各一次，恢复产物起服即用；
- 超界 `--txid` 的 fail-closed 拒绝演示，以及集群 → 单机降级灾难恢复剧本。

## 前置

- Docker 可用、`curl` 与 `jq` 可用；
- 构建或准备容器镜像 `quay.io/xingdongweitu/rena:0.10.5`（或使用源码构建的 `rena` 二进制）：

```bash
docker build -f infra/docker/Dockerfile -t quay.io/xingdongweitu/rena:0.10.5 .
```

## 逐步实操

### 第 1 步：起带备份目录的实例

`--backup-dir` **不配置则备份端点 503 明确拒绝**（不是静默关闭）：

```bash
docker volume create rena-backup-howto-backups

docker run -d --name rena-backup-howto-src \
  -p 3105:3045 \
  -v rena-backup-howto-data:/data \
  -v rena-backup-howto-backups:/backups \
  quay.io/xingdongweitu/rena:0.10.5 \
  serve --storage disk --dir /data --dataset-name default --port 3045 \
  --backup-dir /backups
```

### 第 2 步：播种数据并做第一次备份（拿时间锚 1）

```bash
# 播种 3 条
curl -s -X POST 'http://localhost:3105/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX e: <http://rena-howto/b#>
INSERT DATA { e:v1 e:p "one" . e:v2 e:p "two" . e:v3 e:p "three" . }'
# → 204

# 在线备份（不停服；to= 仅文件名，白名单 [A-Za-z0-9._-]、长度 ≤128——拒路径分隔符）
curl -s -X POST 'http://localhost:3105/$/datasets/default/backup?to=howto-1.rnbk'
# → 200 {"dataset":"default","file":"howto-1.rnbk","maxTxid":42}
```

记下响应里的 `maxTxid`（例中 42）——它是这个备份点的**事务序锚**。`txid` = 全局
单调递增的提交编号；备份响应 JSON 的 `maxTxid` 就是 PITR 锚点，应随备份登记留存。

### 第 3 步：继续写入并做第二次备份（拿时间锚 2）

```bash
# 备份点之后写入 2 条（备份期间写入不受影响：这些事务进增量段，恢复时按上界截断）
curl -s -X POST 'http://localhost:3105/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX e: <http://rena-howto/b#>
INSERT DATA { e:v4 e:p "four" . e:v5 e:p "five" . }'
# → 204（此刻全库 5 条）

curl -s -X POST 'http://localhost:3105/$/datasets/default/backup?to=howto-2.rnbk'
# → 200 {"dataset":"default","file":"howto-2.rnbk","maxTxid":44}
```

`.rnbk` 封套说明：单文件自包含 = **快照体 + 增量段**。单机模式的增量段 = WAL
原样字节；集群模式 = raft committed 段（故集群备份必须在 leader 执行，见第 7 步）。

### 第 4 步：全量恢复——回到备份 2 点

恢复是**离线 CLI 动作**（无在线 restore 端点，不触碰运行中的实例），目标目录
应为空/新目录；产物 = **标准单机 dataset 目录**，向后兼容全部既有工具：

```bash
docker volume create rena-backup-howto-restore

docker run --rm \
  -v rena-backup-howto-backups:/backups:ro \
  -v rena-backup-howto-restore:/restore \
  quay.io/xingdongweitu/rena:0.10.5 \
  restore --backup /backups/howto-2.rnbk --dir /restore
# → {"backup": "/backups/howto-2.rnbk", "dir": "/restore", "restoredTxid": 44,
#    "snapshotBytes": ..., "incrementalBytes": ...}
#   恢复完成（PITR 点 = txid 44）——产物为标准单机 dataset 目录，可直接：
#   rena serve --storage disk --dir /restore
```

恢复产物直接起服验证：

```bash
docker run -d --name rena-backup-howto-restored \
  -p 3106:3045 \
  -v rena-backup-howto-restore:/data \
  quay.io/xingdongweitu/rena:0.10.5 \
  serve --storage disk --dir /data --dataset-name default --port 3045

curl -s -X POST 'http://localhost:3106/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' | \
  jq -r '.results.bindings[0].c.value'
# → 5（= 备份 2 点全量状态）
```

### 第 5 步：PITR——用 `--txid` 恢复到备份 1 时点

`--txid T` 的语义：增量段回放**恰含 txid ≤ T 的全部事务**（> T 丢弃）——「≤ T 落、
> T 丢」；缺省 = 封套头 `max_txid`（即备份点全量）。备份的增量段 = 打包时刻的
完整 WAL 尾（备份不刷新 checkpoint 代），因此**同一 checkpoint 窗口内**的先前
时点可直接用较新备份文件回拨——用备份 2 的文件 + 备份 1 的锚（42）回到备份 1
时点（两次备份紧邻执行即同窗，e2e 断言同形态）：

```bash
docker volume create rena-backup-howto-pitr

docker run --rm \
  -v rena-backup-howto-backups:/backups:ro \
  -v rena-backup-howto-pitr:/restore \
  quay.io/xingdongweitu/rena:0.10.5 \
  restore --backup /backups/howto-2.rnbk --dir /restore --txid 42
# → {"backup": "...", "dir": "/restore", "restoredTxid": 42, ...}

docker run -d --name rena-backup-howto-pitr \
  -p 3107:3045 \
  -v rena-backup-howto-pitr:/data \
  quay.io/xingdongweitu/rena:0.10.5 \
  serve --storage disk --dir /data --dataset-name default --port 3045

curl -s -X POST 'http://localhost:3107/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'PREFIX e: <http://rena-howto/b#>
SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' | \
  jq -r '.results.bindings[0].c.value'
# → 3（v4/v5 的 txid > 42 被丢弃——时点恢复生效）
```

### 第 6 步：超界 fail-closed 演示

`T` 不可超过备份点（`T > max_txid` 拒绝执行，不静默收敛到备份点；检查先于任何
落盘，目标目录零残留）：

```bash
docker volume create rena-backup-howto-overflow

docker run --rm \
  -v rena-backup-howto-backups:/backups:ro \
  -v rena-backup-howto-overflow:/overflow \
  quay.io/xingdongweitu/rena:0.10.5 \
  restore --backup /backups/howto-2.rnbk --dir /overflow --txid 99999
# → CLI 非零退出 + 拒绝文案（PITR 恢复点超过备份点：txid 99999 > max_txid 44）
#   ——检查先于任何落盘，overflow 目录零残留
```

### 第 7 步：集群 → 单机灾难恢复形态

多数派永久丢失、无法重选举时的降级路径（集群部署属于 Rena Enterprise 商业版能力）：

1. **平时**：集群各节点 serve 带 `--backup-dir`（共享或独立备份卷）；
2. **日常备份**：在 **leader** 上 `POST /$/datasets/{ds}/backup?to=...`——follower
   会被 409 NotLeader（`备份请发往 leader`）明确拒绝；
3. **灾难发生**（全集群 down）：取 leader 备份卷中的 `.rnbk`（external 卷不受
   `compose down -v` 影响）；
4. **单机恢复**：`rena restore --backup <备份文件> --dir <新目录>`——raft
   增量段在恢复时自动转写为单机 WAL 记录流；
5. **单机起服**：`rena serve --storage disk --dir <恢复目录> --dataset-name <ds>`，
   全部既有工具可用，后续需要时可再开集群。

端到端可复演断言见 `scripts/bv-backup-e2e.sh`（W4 段即本剧本）。

### 第 8 步：清理

```bash
docker rm -f rena-backup-howto-src rena-backup-howto-restored rena-backup-howto-pitr
docker volume rm rena-backup-howto-data rena-backup-howto-backups \
  rena-backup-howto-restore rena-backup-howto-pitr rena-backup-howto-overflow
```

## 验证（精确断言式）

1. **备份响应契约**：两次备份均 200，响应 JSON 恰含 `dataset`/`file`/`maxTxid`
   三字段，且 `howto-2.rnbk` 的 `maxTxid` 严格大于 `howto-1.rnbk`；
2. **全量恢复**：恢复实例（3106）COUNT = 5，且写读 roundtrip 可用（再 INSERT
   一条成功，COUNT 变 6）；
3. **PITR 精确性**：`--txid <锚 1>` 恢复实例（3107）COUNT = 3——恰为备份 1 点
   状态，锚后事务全部不可见；
4. **超界拒绝**：`--txid` 大于备份点 → CLI 非零退出，目标目录无任何落盘产物；
5. **不停服**：第 3 步写入在两次备份之间全部即时 204——备份全程服务可查。

## 边界与排障

- **PITR 有效窗口（如实）**：增量段 = 备份时刻的 WAL 尾（快照体 = 上次 checkpoint
  时的正式快照）。同窗回拨（如本教程第 5 步）依赖两次备份间**没有发生** checkpoint
  （周期 60s / 未 checkpoint 提交数 ≥ 2,000 会把窗口前移）——跨窗的更早时点不受
  契约保障，**回到更早时点应使用更早的备份文件**（按备份登记留存 `maxTxid`）。
  `T > max_txid` 恒拒（不静默收敛到备份点）。
- **无增量备份链**：每次备份自包含（全量快照 + 增量段单文件），不做 level-1/2
  差分链——备份体积随库规模线性，规划存储时按全量估。
- **无压缩、无加密、无 S3/对象存储直传**：备份文件为原始封套字节，外发归档
  自行加密/压缩。
- **恢复 = 新目录离线动作**：不覆盖运行中的实例数据；不要在实例运行中直接复制
  数据目录（WAL 与数据文件可能不一致）——在线导出走备份端点。
- **跨 dataset 一致性快照不做**：备份单位 = 单 dataset，多库场景逐库备份。
- **集群备份限 leader**：follower 增量段可能落后，409 错误明确非静默。
- 备份端点 503：serve 未配 `--backup-dir`——加参重启即可；400：`to=` 含路径
  分隔符或全点名 `.`/`..`——只给文件名。
- 小规模不停服导出也可用 SPARQL CONSTRUCT / GSP GET 按图导出（受 body 上限
  约束，适合小图，非完整备份手段）。

## 深入

- [operations.md §3——备份与恢复（PITR）](../operations.md#3-备份与恢复pitr)：
  语义全录 + §3.3 灾难恢复剧本 + §3.4 边界表；
- [api-reference §1](../api-reference.md#1-端点速查表)：backup 端点行（Admin 档、
  错误码 503/400/409 契约）；
- [deployment.md 数据持久化](../deployment.md#数据持久化)：WAL/checkpoint 行为
  与崩溃恢复（备份是它的上层手段，非替代）；
- 端到端验收脚本（本教程流程的自动化断言版）：`scripts/bv-backup-e2e.sh`
  （W1 在线备份不停服 / W2 全量恢复 / W3 PITR + 超界拒绝 / W4 集群→单机）；
- 集群高可用部署与故障转移剧本：随 Rena Enterprise 商业发行版提供。
