# 用 Agent 会话与记忆端点构建有记忆的 Agent 协同

> 结果预览：你的 Agent 通过 `/dataset/{ds}/agent/*` 端点族（10 条）在 rena 上开一个**钉扎 MVCC 快照**的会话，读取稳定的图邻域上下文，把产出写进自己的 draft 图，经 **draft → submit → promote → 人在环 review** 两段写进入正式知识（semantic + temporal + audit 单事务落账），进程被 kill 后 resume 仍能恢复并诚实报告版本漂移。适用版本 **v0.10.5**。深入：[API 速查 §6A](../api-reference.md#6a-agent-记忆与协同) · [统一 API 网关标准](../../02-design/api/rena-api-standard.md)。

## 你将达成

成功后你会看到：

1. `POST /agent/sessions` 返回 `201 {"sessionId":"s-...","snapshotVersion":7,...}`；
2. 会话期间外部新写入对 `context` **不可见**（快照冻结），`refresh` 后版本推进、新数据可见；
3. `draft` 写入返回 `201 {"draftGraph":"urn:rena:agent:default:draft:explorer:c1","count":3}`；
4. `promote` 提交后 proposals 列表出现一条 `state:"pending"`，review `approve` 后返回 `{"state":"Executed","tripleCount":3}`；
5. `semantic` 图恰好 3 条、`temporal` 图恰好 3 条 `agent:recordedAt`、`audit` 图恰一条 `agent:CommitRecord`；
6. kill 进程重启后 `resume` 返回 `{"resumed":true,"drift":...}`——无外部写 `drift=null`，有外部写 `drift={"recorded":N,"current":M}`。

## 前置

- rena **v0.10.5**；本教程用 **disk 引擎**（快照钉扎/resume/审计持久化的完整语义需要落盘）：`--storage disk --dir <目录>`；
- curl（Windows / 代理环境注意：必要时前置 `NO_PROXY=127.0.0.1,localhost`，本文省略）。**Windows Git Bash 额外注意**：向原生 `curl.exe` 传含中文的命令行参数会被按控制台代码页改写（服务端报 400 `invalid unicode code point`）——含中文的 JSON body 请写入临时文件后 `--data-binary @file.json` 发送（Linux 不受影响）；
- 端点族前缀 `/dataset/{ds}/agent`，ACL 全部 Read/Write 档见下表；本教程 `ds=default`。

记忆布局（八类命名图，IRI 单源 `urn:rena:agent:{ds}:{kind}`）：

| kind | 图 IRI | 用途 |
|------|--------|------|
| semantic | `urn:rena:agent:default:semantic` | 正式知识（promote approve 落账） |
| temporal | `urn:rena:agent:default:temporal` | 逐三元组 `agent:recordedAt` 时态注解（RDF 1.2 quoted triple 形态 `<<s p o>> agent:recordedAt "..."`） |
| audit | `urn:rena:agent:default:audit` | Proposal / CommitRecord 状态机（跨重启持久） |
| draft:{agentId}:{commandId} | `urn:rena:agent:default:draft:explorer:c1` | Agent 草稿（幂等 upsert，超 100k 条 413） |
| session:{sessionId} | `urn:rena:agent:default:session:s-...` | 会话记录图（DELETE 会话后数据仍保留） |
| episodic / procedural / derivation | `urn:rena:agent:default:episodic` 等 | 预留位（v1 未由端点面写） |

另有一条 **OAG 工具审计图** `urn:rena:oag:audit`：draft/promote/review 三写端点各落一条 ToolCall（tool=`agent-draft` / `agent-promote-submit` / `agent-promote-review`）。

**权限基线（v1）**：Agent 默认只写 draft/session 图——基线集 `{ReadMemory, WriteDraft, WriteSession, SubmitPromote}`；**任何 Agent 不能直写 semantic 图**（`DirectWriteSemantic` v1 无授予通道）。可用 `--agent-permissions <FILE>` 覆盖：行式 `agentId=scope1,scope2`（scope 名精确大小写 `ReadMemory|WriteDraft|WriteSession|SubmitPromote`；`#` 注释/空行跳过；**显式授予即全量替代基线**——未列出的 scope 一律拒绝；含 `DirectWriteSemantic` 或未知 scope = 启动 fail-fast）。

## 逐步实操

### 1. 启动服务（disk 引擎）

```bash
rena serve --port 3101 --storage disk --dir ./agent-demo-data --dataset-name default
curl -s http://127.0.0.1:3101/$/health
# → {"status":"ok"}
```

### 2. 预置基础数据（GSP 写默认图）

```bash
curl -s -X POST 'http://127.0.0.1:3101/dataset/default/data?default' \
  -H 'Content-Type: text/turtle' \
  --data-binary '<urn:t:before> <urn:t:edge> <urn:t:visible> .'
# → 200
```

### 3. 开会话（快照钉扎）

```bash
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/sessions \
  -H 'Content-Type: application/json' \
  -d '{"agentId":"explorer"}'
# → 201 {"sessionId":"s-1756...-0","agentId":"explorer","snapshotVersion":7,"createdAt":"..."}
```

记下 `sessionId`（下文 `$SID`）与 `snapshotVersion`。会话表上限 10_000（`MAX_AGENT_SESSIONS`），超限 429。

查会话元数据：

```bash
curl -s http://127.0.0.1:3101/dataset/default/agent/sessions/$SID
# → {"sessionId":"...","agentId":"explorer","dataset":"default",
#    "snapshotVersion":7,"createdAt":"...","refreshedAt":...}
```

### 4. context：钉扎快照上的双向 BFS

```bash
curl -s 'http://127.0.0.1:3101/dataset/default/agent/memory/context?sessionId='$SID'&seed=urn:t:before&depth=1'
# → {"nodes":["<urn:t:before>","<urn:t:visible>"],
#    "edges":[["<urn:t:before>","<urn:t:edge>","<urn:t:visible>"]],"truncated":false}
```

参数：`sessionId` 与 `seed`（IRI）必填；`depth` 缺省 1 / 上限 3（超界 400）；`limit` 缺省 1000 / 上限 10_000。Term 呈现为 N-Triples 词法。

**快照冻结验证**——外部再写一条，会话看不见：

```bash
curl -s -X POST 'http://127.0.0.1:3101/dataset/default/data?default' \
  -H 'Content-Type: text/turtle' \
  --data-binary '<urn:t:after> <urn:t:edge> <urn:t:hidden-until-refresh> .'

curl -s 'http://127.0.0.1:3101/dataset/default/agent/memory/context?sessionId='$SID'&seed=urn:t:after&depth=1'
# → nodes 只含 seed 自身（不含 urn:t:hidden-until-refresh）——disk 会话冻结在开启时快照
```

### 5. refresh：显式重绑快照

```bash
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/sessions/$SID/refresh \
  -H 'Content-Type: application/json' -d '{}'
# → {"snapshotVersion":9}（比开启时推进）

curl -s 'http://127.0.0.1:3101/dataset/default/agent/memory/context?sessionId='$SID'&seed=urn:t:after&depth=1'
# → 现在能看到 <urn:t:hidden-until-refresh>
```

### 6. draft：两段写前段（Agent 唯一合法写图）

```bash
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/memory/draft \
  -H 'Content-Type: application/json' \
  -d '{"sessionId":"'$SID'","commandId":"c1","turtle":"<urn:t:subject> <urn:t:knows> <urn:t:one> .\n<urn:t:subject> <urn:t:knows> <urn:t:two> .\n<urn:t:subject> <urn:t:name> \"demo\" ."}'
# → 201 {"draftGraph":"urn:rena:agent:default:draft:explorer:c1","count":3}
```

要点：draft 图 IRI = `urn:rena:agent:{ds}:draft:{agentId}:{commandId}`（`commandId` 缺省自动生成 `cmd-{n}`）；同一 graph 重复 draft 是**幂等 upsert**；Turtle 解析失败 400；无 WriteDraft 权限 403；超 100k 条 413。

### 7. promote submit：人在环提案

```bash
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/promote \
  -H 'Content-Type: application/json' \
  -d '{"sessionId":"'$SID'","draftGraph":"urn:rena:agent:default:draft:explorer:c1","summary":"首批关系抽取"}'
# → 201 {"proposalId":"urn:rena:agent:proposal:1756...-0","state":"pending"}
```

空 draft 400 / draft 图布局不符 400 / 无 SubmitPromote 权限 403。记下 `proposalId`（`$PID`）。

### 8. 人在环 review（approve / reject）

```bash
# 查待决提案（audit 图查询，跨重启持久）
curl -s 'http://127.0.0.1:3101/dataset/default/agent/proposals?state=pending'
# → {"proposals":[{"proposalId":"...","state":"pending","draftGraph":"...",
#    "submittedBy":"...","submittedAt":"...","summary":"...","tripleCount":3,...}]}

# approve —— 单事务写 semantic + temporal 注解 + CommitRecord
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/proposals/$PID/review \
  -H 'Content-Type: application/json' \
  -d '{"decision":"approve","by":"human-reviewer"}'
# → 200 {"state":"Executed","tripleCount":3,"proposal":"urn:rena:agent:proposal:..."}
```

reject 形态（`reason` 必填）：

```bash
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/proposals/$PID2/review \
  -H 'Content-Type: application/json' \
  -d '{"decision":"reject","by":"human-reviewer","reason":"来源不可靠"}'
```

注意：`decision` 仅收 `approve|reject`——`modify` 已移除，返回 400 且文案指认等价工作流「reject + 修改 draft + 重新 submit」；已决 proposal 再 review → 409；`annotate`（可选 bool，缺省 true）控制 approve 时是否附时态注解。审批者身份：`--auth` 层认证用户优先，body `by` 次之，缺省 `anonymous`。

### 9. 审计三图查询（semantic / temporal / audit）

```bash
Q() { curl -s -X POST http://127.0.0.1:3101/dataset/default/sparql \
  -H 'Content-Type: application/sparql-query' -H 'Accept: application/sparql-results+json' \
  --data-binary "$1"; }

Q 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:agent:default:semantic> { ?s ?p ?o } }'
# → n=3（semantic 完整接收 draft）

Q 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:agent:default:temporal> {
      ?s <https://rena.dev/agent#recordedAt> ?t } }'
# → n=3（temporal 逐三元组记录 recordedAt）

Q 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:agent:default:audit> {
      ?r a <https://rena.dev/agent#CommitRecord> ;
         <https://rena.dev/agent#proposal> <'$PID'> } }'
# → n=1（agent audit 唯一 CommitRecord）

Q 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> {
      ?c <https://rena.dev/oag#tool> "agent-draft" ;
         <https://rena.dev/oag#callStatus> "ok" } }'
# → n=1（机制写端点 ToolCall 审计）
```

### 10. kill / 重启后 resume（drift 诚实报告）

```bash
# 再开一个用于重启实验的会话
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/sessions \
  -H 'Content-Type: application/json' -d '{"agentId":"restart-agent"}'
# → 201 {"sessionId":"s-...","snapshotVersion":V,...}   记为 $RID 与 $V

# kill 服务进程（Ctrl-C 或 kill），重启（同一 --dir）：
rena serve --port 3101 --storage disk --dir ./agent-demo-data --dataset-name default

# resume：从 session 图持久记录重建
curl -s -X POST http://127.0.0.1:3101/dataset/default/agent/sessions/$RID/resume \
  -H 'Content-Type: application/json' -d '{}'
# → 200 {"sessionId":"...","snapshotVersion":$V,"drift":null,"resumed":true}
```

`drift=null` 表示记录版本与当前已提交版本一致（停机窗无外部写）。制造漂移再验：

```bash
# 写一条外部数据 → 查当前版本
curl -s -X POST 'http://127.0.0.1:3101/dataset/default/data?default' \
  -H 'Content-Type: text/turtle' \
  --data-binary '<urn:t:drift> <urn:t:edge> <urn:t:new-world> .'
curl -s http://127.0.0.1:3101/dataset/default/version
# → {"committedVersion":C,"pinnedCount":0}   记为 $C

# 再次 kill + 重启，再 resume：
# → {"drift":{"recorded":$V,"current":$C},"resumed":true}
```

应用侧约定：接受漂移后调 `refresh` 推进会话到当前快照。

### 11. 关闭会话

```bash
curl -s -o /dev/null -w '%{http_code}\n' -X DELETE \
  http://127.0.0.1:3101/dataset/default/agent/sessions/$RID
# → 204（表摘除；session 图数据保留）
# 之后 GET 该 session → 404
```

## 验证

看到以下全部成立即成功（断言式）：

- `draft` 响应的 `draftGraph` **逐字符**等于 `urn:rena:agent:default:draft:explorer:c1`（owner/command 布局精确）；
- review approve 响应 `state == "Executed"` 且 `tripleCount == 3`；
- semantic 图 `COUNT == 3`、temporal 图 `recordedAt COUNT == 3`、audit 图该 proposal 的 `CommitRecord COUNT == 1`；
- 空试：对一个不存在的 draft 图（如 `urn:rena:agent:default:draft:writer:empty-0`）调 promote → 400，且 semantic/audit 计数不变（失败不落账）；
- `modify` 决策 → 400，文案含「modify 已移除」；proposal 仍 `pending`；
- 重启后 `GET /agent/proposals?state=all` 仍能看到该 proposal（`state:"executed"`、`tripleCount:3`），semantic/CommitRecord 计数不变（持久）。

## 边界与排障

已知边界：

- **Agent 不能直写 semantic**：这是权限基线而非配置项——写正式知识唯一通道 = promote + review（`DirectWriteSemantic` v1 无授予通道，配置含它启动即报错）；
- **turn 层语义不在 HTTP 面**：会话级 append/recall/context 的**业务策略**（对话轮记录与召回）已迁独立 `rena-agent-sdk` crate，不属于数据库 HTTP 承诺——机制原语（context/draft/promote）才是本端点族的承诺面；
- **context 钉扎 vs WS/stream 最新视图**：`/agent/memory/context` 在会话钉扎快照上；`/agent/stream`（WebSocket）在最新视图——同一 BFS 单源函数，数据面不同（见 [websocket-streaming.md](websocket-streaming.md)）；
- **MemoryDataset 钉扎面 400 诚实降级**：完整快照钉扎语义需要 disk 引擎（本教程用 disk 即为此）；
- DELETE session 只摘表——session 图与 audit 数据保留（可追溯）。

常见错误对照：

| 症状 | 原因 | 处置 |
|------|------|------|
| `400 depth must be <= 3` / `limit must be <= 10000` | context 参数超界 | depth ≤3、limit ≤10_000 |
| `400` promote「空 draft」 | draftGraph 无数据或布局不符 | 先成功 draft 再 promote；核对 draftGraph 逐字符 |
| `400` review「modify 已移除」 | 用了 `decision:"modify"` | reject + 修改 draft + 重新 submit |
| `403 permission denied: WriteDraft` | 该 agentId 被 `--agent-permissions` 显式授予且未含 WriteDraft（显式授予即全量替代） | 补 scope 或删掉该行回基线 |
| `404 session not found` | 会话不存在 / 已 DELETE；或 resume 的会话从未开启 | 重开 session |
| `400` resume「属于 dataset X」 | session 属于别的 dataset（跨 ds resume 拒） | 在原 dataset 上 resume |
| `409` review 冲突 | proposal 已决（Executed/Rejected）再 review | 查 `?state=all` 确认状态 |
| `413` draft 超限 | 单 draft 超 EditSet 100k 条 | 拆分 command 分批 |
| `429` 开会话 | 会话表超 10_000 | DELETE 闲置会话 |

## 深入

- [API 速查 §6A Agent 记忆与协同](../api-reference.md#6a-agent-记忆与协同)——端点表 + 最小闭环 curl；
- [API 参考 §6A Agent 记忆与协同](../api-reference.md#6a-agent-记忆与协同)——API 契约 SSOT；
- [configuration.md](../configuration.md)——`--agent-permissions` 参数；
- [websocket-streaming.md](websocket-streaming.md)——最新视图低延迟邻域（与 context 互补）；
- [mcp-integration.md](mcp-integration.md)——把工具面经 MCP 暴露给通用 Agent 客户端。
