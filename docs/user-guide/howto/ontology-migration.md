# 在线升级本体：零停机迁移 + 版本钉扎 + 会话 resume

> 本教程演示 rena 的「多版本并发升级」运维四步：装载新版本
> 本体 → 注册进本体版本注册表 → **dryRun 影子试算**（净增删 + SHACL 门，零副作用）→
> 执行迁移（影子物化 + 净编辑集 + **单事务终写**——数据 + `current` 原子翻转 + 审计
> 同生共死，任一步失败零残留）。配套钉扎读（升级前态可复演）与 kill 重启后的会话
> `resume`（drift 精确报告）。适用版本 **v0.10.5**。
>
> 深入：[operations.md §7A 在线本体升级](../operations.md#7a-在线本体升级) ·
> [api-reference §6E](../api-reference.md#6e-版本钉扎--本体版本注册--在线迁移) ·
> [统一 API 网关标准](../../02-design/api/rena-api-standard.md) ·
> [SPARQL 1.1 Update](https://www.w3.org/TR/sparql11-update/) ·
> [GSP](https://www.w3.org/TR/sparql11-http-rdf-update/) ·
> [RDF 1.1 Turtle](https://www.w3.org/TR/turtle/)

## 你将构建/达成

- 一个跑在 `localhost:3108` 的 disk 实例：现役本体 v1 + 旧谓语数据；
- 一次完整的谓语改名迁移：dryRun 看净增删 → 执行后 `current` 原子翻到 v2、并发读
  只见旧态或新态（无中间态）；
- 一次 SHACL 门拦截演练（422 零残留）；
- 配套面：`POST /pins` + `?version=` 钉扎读升级前态；`kill` 后会话 resume 的
  drift 报告。

## 前置

- Docker 可用、`curl` 与 `jq` 可用；
- 构建或准备容器镜像 `quay.io/xingdongweitu/rena:0.10.5`：

```bash
docker build -f infra/docker/Dockerfile -t quay.io/xingdongweitu/rena:0.10.5 .
```

## 逐步实操

### 第 0 步：起实例并播种 v1 现役态

```bash
docker run -d --name rena-mig-howto \
  -p 3108:3045 \
  -v rena-mig-howto-data:/data \
  quay.io/xingdongweitu/rena:0.10.5 \
  serve --storage disk --dir /data --dataset-name default --port 3045
```

播种旧谓语数据（示例 3 条；e2e 同形态跑的是 200 条——规模不影响语义）：

```bash
curl -s -X POST 'http://localhost:3108/dataset/default/data?default' \
  -H 'Content-Type: application/n-triples' \
  --data-binary '<urn:m:s1> <urn:m:old> "v1" .
<urn:m:s2> <urn:m:old> "v2" .
<urn:m:s3> <urn:m:old> "v3" .'
# → 200
```

注册 v1 为现役本体（`makeCurrent=true`）。注册端点一步完成「本体图装载 + registry
登记」：body 即本体内容（Turtle，GSP 七格式分派面复用），`?graph=` 是本体落位命名图：

```bash
curl -s -X POST \
  'http://localhost:3108/dataset/default/ontology/versions?graph=http%3A%2F%2Fex%2Fontology%2F1&versionInfo=1.0&makeCurrent=true' \
  -H 'Content-Type: text/turtle' \
  --data-binary '<http://ex/ontology/1> a <http://www.w3.org/2002/07/owl#Ontology> .'
# → 201 {"graph":"http://ex/ontology/1","versionInfo":"1.0","status":"current",
#        "previousCurrent":[],"registryGraph":"urn:rena:sys:ontology:default"}
#   （registry 图 = urn:rena:sys:ontology:{ds}——随库名；本例 ds=default）
```

### 第 1 步：装载并注册新版本本体 v2（先挂非现役）

```bash
curl -s -X POST \
  'http://localhost:3108/dataset/default/ontology/versions?graph=http%3A%2F%2Fex%2Fontology%2F2&versionInfo=2.0&makeCurrent=false' \
  -H 'Content-Type: text/turtle' \
  --data-binary '<http://ex/ontology/2> a <http://www.w3.org/2002/07/owl#Ontology> .'
# → 201 {"graph":"http://ex/ontology/2","versionInfo":"2.0",
#        "status":"registered","previousCurrent":[],"registryGraph":"..."}

curl -s 'http://localhost:3108/dataset/default/ontology/versions' | jq .
# → {"versions":[{"graph":"http://ex/ontology/1","versionInfo":"1.0",
#                 "status":"current","loadedAt":...},
#                {"graph":"http://ex/ontology/2","versionInfo":"2.0",
#                 "status":"registered","loadedAt":...}],
#    "current":"http://ex/ontology/1"}
```

同 graph 重注册 = upsert（versionInfo/loadedAt 覆写，status 不动——仅
`makeCurrent=true` 提升）；`priorVersion`/`backwardCompatibleWith` 可选参数提供
才覆写。

### 第 2 步：dryRun 影子试算（净增删 + SHACL 门，零副作用）

迁移脚本 v1 支持四型操作：INSERT DATA / DELETE DATA / DELETE WHERE /
DELETE-INSERT-WHERE（图管理/LOAD 拒 422）。本例做谓语改名 `<urn:m:old>` →
`<urn:m:new>`，先 `dryRun`：

```bash
curl -s -X POST 'http://localhost:3108/dataset/default/migration' \
  -H 'Content-Type: application/json' \
  -d '{"script":"DELETE { ?s <urn:m:old> ?o } INSERT { ?s <urn:m:new> ?o } WHERE { ?s <urn:m:old> ?o }","dryRun":true,"note":"rename-predicate"}'
# → {"dryRun":true,"migrated":false,"scriptHash":"<hex16>",
#    "deleteCount":3,"insertCount":3,"conforms":null,"operationCount":1}
```

- `deleteCount`/`insertCount` = 影子态净编辑集条数（这里各 3——逐条改名）；
- 未给 `shapesGraph` 时 `conforms` 为 null；给了则同管线跑 SHACL 门；
- dryRun **零副作用**：不开真实事务、不留审计。

要带 SHACL 门试算，先装载 shapes 图，再传 `"shapesGraph"`（见第 4 步的 shapes 内容）。

### 第 3 步：执行迁移——单事务终写 + current 原子翻转

```bash
curl -s -X POST 'http://localhost:3108/dataset/default/migration' \
  -H 'Content-Type: application/json' \
  -d '{"script":"DELETE { ?s <urn:m:old> ?o } INSERT { ?s <urn:m:new> ?o } WHERE { ?s <urn:m:old> ?o }","makeCurrent":"http://ex/ontology/2","note":"rename-predicate"}'
# → {"migrated":true,"scriptHash":"...","deleteCount":3,"insertCount":3,
#    "conforms":null,"fromVersion":"http://ex/ontology/1",
#    "current":"http://ex/ontology/2","previousCurrent":["http://ex/ontology/1"],
#    "auditRecord":"urn:rena:migration:default:<atMs>:<hash>"}
```

原子性口径：影子库（committed 快照拷贝）逐 op 顺序物化 → 净编辑集
→ **单事务终写**（数据 + registry 翻转 + 审计 MigrationRecord 同生共死）。并发读
只见完整旧态或完整新态；迁移期间有并发提交插队 → 409（版本锚防线，编辑集零写入
放弃，重试即可）。

```bash
# 编辑生效核对
curl -s -X POST 'http://localhost:3108/dataset/default/sparql' \
  -H 'Content-Type: application/sparql-query' \
  -H 'Accept: application/sparql-results+json' \
  -d 'SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:m:old> ?o }' | jq -r '.results.bindings[0].c.value'
# → 0
curl -s -X POST 'http://localhost:3108/dataset/default/sparql' \
  -H 'Content-Type: application/sparql-query' \
  -H 'Accept: application/sparql-results+json' \
  -d 'SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:m:new> ?o }' | jq -r '.results.bindings[0].c.value'
# → 3
```

审计记录落在 `urn:rena:sys:audit` 图（词汇命名空间 `https://rena.dev/ns/`：
scriptHash/outcome/deleteCount/insertCount/fromVersion/toVersion/at——dryRun 不留审计）：

```bash
curl -s -X POST 'http://localhost:3108/dataset/default/sparql' \
  -H 'Content-Type: application/sparql-query' \
  -d 'SELECT ?rec ?outcome WHERE { GRAPH <urn:rena:sys:audit> { ?rec a <https://rena.dev/ns/MigrationRecord> ; <https://rena.dev/ns/outcome> ?outcome } }'
```

### 第 4 步：SHACL 门拦截演练（422 零残留）

装载 shapes：`ex:Thing` 必须有 `ex:name`（minCount 1）：

```bash
curl -s -X POST 'http://localhost:3108/dataset/default/data?graph=http%3A%2F%2Fex%2Fshapes' \
  -H 'Content-Type: text/turtle' \
  --data-binary 'PREFIX sh: <http://www.w3.org/ns/shacl#>
PREFIX ex: <http://ex/>
ex:ThingShape a sh:NodeShape ; sh:targetClass ex:Thing ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ] .'
# → 201
```

提交一条会产出违例数据的迁移（插入 `ex:Thing` 但不给 name）：

```bash
curl -s -o /dev/null -w "%{http_code}\n" -X POST 'http://localhost:3108/dataset/default/migration' \
  -H 'Content-Type: application/json' \
  -d '{"script":"INSERT DATA { <urn:x> a <http://ex/Thing> }","shapesGraph":"http://ex/shapes"}'
# → 422，响应体：
#   {"migrated":false,"conforms":false,"violationCount":1,"truncated":false,
#    "focusNodes":["<urn:x>"],"scriptHash":"...","note":"SHACL 门不过——真实库零写入…"}
```

```bash
# 违例写入零残留 + current 未翻（仍 ont2）+ 审计图零新增——三断言一次核对
curl -s -X POST 'http://localhost:3108/dataset/default/sparql' \
  -H 'Content-Type: application/sparql-query' \
  -d 'SELECT (COUNT(*) AS ?c) WHERE { ?s a <http://ex/Thing> }'
# → 0
curl -s 'http://localhost:3108/dataset/default/ontology/versions' | jq -r '.current'
# → http://ex/ontology/2
```

### 第 5 步：配套——钉扎读（升级前态可复演）

版本坐标（`committedVersion` = 持久 txid，跨进程/跨节点同一）与钉扎票。**生产
节奏**：在执行迁移（第 3 步）**之前**先 `POST /pins` 拿票，升级后用
`?version=<ticketId>` 在冻结快照上查询，即可随时复演升级前态（对拍/审计）。

```bash
curl -s 'http://localhost:3108/dataset/default/version'
# → {"committedVersion":N,"pinnedCount":0}

curl -s -X POST 'http://localhost:3108/dataset/default/pins'
# → 201 {"ticketId":1,"version":N,"pinnedAtMs":...}   ← 记下 ticketId

# 冻结语义演示：钉扎后写一条新数据……
curl -s -X POST 'http://localhost:3108/dataset/default/data?default' \
  -H 'Content-Type: application/n-triples' \
  --data-binary '<urn:p:after> <urn:p:pin> "later" .'

# ……持票查询看不到它（快照冻结在出票时刻）：
curl -s -X POST 'http://localhost:3108/dataset/default/sparql?version=1' \
  -H 'Content-Type: application/sparql-query' \
  -d 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' | jq -r '.results.bindings[0].c.value'
# → 出票时刻的全库计数（不含 urn:p:after）

# 无票查询看得到（最新视图）——两口径差 = 冻结生效
curl -s -X POST 'http://localhost:3108/dataset/default/sparql' \
  -H 'Content-Type: application/sparql-query' \
  -d 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' | jq -r '.results.bindings[0].c.value'
```

边界：钉扎上限 128（fail-closed 超限拒）；写端点带 `version` → 400；已释放票 →
410（文案引导走 PITR `--txid` 时点恢复，见 [backup-pitr.md](backup-pitr.md)）；用后
`DELETE /dataset/{ds}/pins/1` 释放（204，未知 404）；memory 引擎钉扎面 400 诚实降级
（钉扎语义 disk 原生）。

### 第 6 步：配套——kill 后会话 resume（drift 报告）

```bash
# 开会话（钉扎当时快照）
curl -s -X POST 'http://localhost:3108/dataset/default/agent/sessions' \
  -H 'Content-Type: application/json' -d '{"agentId":"howto-agent"}'
# → 201 {"sessionId":"s-...","snapshotVersion":N,...}   ← 记下 sessionId

# 模拟进程故障 + 外部写
docker kill rena-mig-howto && docker start rena-mig-howto
sleep 3
curl -s -X POST 'http://localhost:3108/dataset/default/data?default' \
  -H 'Content-Type: application/n-triples' \
  --data-binary '<urn:d:a> <urn:d:p> "drift" .'

# resume：重钉当前快照 + drift 诚实报告
curl -s -X POST \
  'http://localhost:3108/dataset/default/agent/sessions/s-.../resume' \
  -H 'Content-Type: application/json' -d '{}'
# → {"sessionId":"s-...","agentId":"howto-agent","snapshotVersion":N,
#    "drift":{"recorded":N0,"current":N1},"resumed":true}
```

`drift.recorded` = 会话开启时记录的坐标（持久 txid——重启不回退），`drift.current`
= resume 时刻实测坐标；有外部写时精确呈报差值，应用接受漂移后走
`POST /agent/sessions/{sid}/refresh` 推进。会话从未开启 → 404；跨 dataset 使用 → 400。

### 第 7 步：清理

```bash
docker rm -f rena-mig-howto
docker volume rm rena-mig-howto-data
```

## 验证（精确断言式）

1. **注册契约**：v1 注册 201 且 `status:"current"`；v2 注册 201 且
   `status:"registered"`；GET 列表 `current = http://ex/ontology/1`；
2. **dryRun 零副作用**：`dryRun:true` 响应 `migrated:false`、`deleteCount:3`、
   `insertCount:3`；dryRun 后默认图 `<urn:m:old>` 计数仍 = 3；
3. **执行原子翻转**：成功迁移响应 `migrated:true`、`current =
   http://ex/ontology/2`；查询面 `<urn:m:old>` = 0 且 `<urn:m:new>` = 3；
4. **SHACL 门**：违例迁移 422 且 `conforms:false`；`ex:Thing` 计数 = 0（零残留）、
   `current` 未变、审计图 MigrationRecord 计数不变；
5. **钉扎读**：出票后写入的 `urn:p:after` 在持票查询（`?version=1`）中不可见、
   在无票查询中可见——冻结生效；`DELETE` 票后再持票查询 → 410；
6. **resume**：kill 重启后 resume 返回 `resumed:true`；外部写后 `drift.current >
   drift.recorded`。

## 边界与排障

- **护栏**：迁移 ops ≤1024 / 影子 ≤2M quads（超界 422 精确文案）；body ≤8MB；
  脚本仅四型写操作（LOAD/CLEAR/DROP 等 → 422）；
- **`makeCurrent` 预校验**：目标图必须**已注册**本体版本——未注册 400（文案引导先
  POST `/ontology/versions`），fail-fast 在影子构建前；
- **SHACL 门只对默认图**；启用 `--reasoning` 时迁移终写在同一事务 prepare 物化
  （与 Update/Action/Bulk/Kafka 共用 per-dataset 推理写门）；
- **v1 不支持流中删除/本体回滚**：回滚 = 写反向迁移脚本 + `makeCurrent` 回翻；
  迁移中途被 kill 的安全边界靠单事务终写（要么全成、要么零残留）；
- **409（版本锚）**：迁移期间有并发提交插队——编辑集基于过期影子被放弃零写入，
  重跑即可（迁移是低频管理操作）；
- dryRun 的 `conforms:null` 不是错误——只是未配 `shapesGraph`；
- memory 引擎上 version 端点 200（纪元可读面）但 `POST /pins` 400 诚实降级；
  本教程流程须 disk 实例。

## 深入

- [operations.md §7A——在线本体升级](../operations.md#7a-在线本体升级)：
  四步口径 + 护栏/边界全录；
- [api-reference §6E——版本钉扎/本体版本注册/在线迁移](../api-reference.md#6e-版本钉扎--本体版本注册--在线迁移)：
  端点表与参数契约；
- [api-reference §6A——Agent 记忆与协同](../api-reference.md#6a-agent-记忆与协同)：
  会话/context/draft→promote 全端点族；
- [backup-pitr.md](backup-pitr.md)：钉扎票释放后的 410 引导落点——`--txid` 时点恢复；
- 端到端验收脚本（本教程流程的自动化断言版，17 项）：`scripts/bz-migration-e2e.sh`；
  行为锁：`crates/rena-fuseki/tests/int_bz_version.rs`（INT-231~240）；
- W3C：[SPARQL 1.1 Update](https://www.w3.org/TR/sparql11-update/) ·
  [GSP](https://www.w3.org/TR/sparql11-http-rdf-update/) ·
  [RDF 1.1 Turtle](https://www.w3.org/TR/turtle/)。
