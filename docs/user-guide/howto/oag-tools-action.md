# 注册工具与动作管线：OAG tools 与 action

> 目标：把「数据查询 / 逻辑查询 / 业务动作」三类能力注册成**可被发现、可被调用、全量审计**的工具面——LLM Agent 或外部系统经 HTTP、兼容 `/dataset/{ds}/mcp` 或**统一网关 `/mcp`（`OagToolsPlugin`，`v0.10.4` 起新增）**安全调用；同时支持为 `rena:ActionType` 声明 `rena:simulationFacet` 接入 ON-HDS 因果推演与可执行单源双路（`v0.10.5` `#140` 补齐 `rena:paramIsActor` 显式主体参数绑定）。适用版本 **v0.10.5**。
> 深入：[api-reference §6/§6A-6B](../api-reference.md) · [统一 API 网关标准](../../02-design/api/rena-api-standard.md)

## 你将构建/达成

一个装配了两个定义文件的服务：`GET /dataset/{ds}/oag/tools` 列出三类工具；POST 调用一个 DataTool（参数化 SPARQL）、一个 LogicTool（CONSTRUCT）、一个 ActionTool（触发 action 管线写入业务图，回执 `Committed`）；并查到双审计档。

## 前置

- rena **v0.10.5**（本地 `rena` 二进制或 `quay.io/xingdongweitu/rena:0.10.5` 容器镜像）。
- 两个 Turtle 定义文件：`--actions-file`（ActionType 定义）与 `--oag-tools-file`（工具定义）。
- **装载 fail-fast**：定义文件解析/编译任一失败，服务启动即报错退出——不会静默降级。

## 逐步实操

### 1. 写 ActionType 定义（actions.ttl）——模板路径

ActionType 词汇表：`rena:version`（版本）、`rena:parameterShape`（SHACL 参数校验）、`rena:updateTemplate`（SPARQL INSERT 模板）；进阶面 `rena:targetClass`/`rena:submissionCriteria`（提交前准则）/`rena:functionRule`（函数路径，需进程内注册函数——服务形态外不涉及）。

```turtle
PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <http://example.org/ns#>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<http://example.org/action/SetNodeStatus>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:node ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:status ; sh:datatype xsd:string ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "INSERT { ?node <http://example.org/ns/status> ?status } WHERE {}" .
```

### 1.1 进阶：为 `ActionType` 声明 `rena:simulationFacet`（`v0.10.4` 单源双路）

当动作不仅修改业务三元组，还需要参与 ON-HDS 因果分支的 `rehearse` / `plan` / 动态动作枚举（`actor_actions`）时，可为同一 `rena:ActionType` 追加 `rena:simulationFacet`：

- 定义字段：`rena:simActionId`、`rena:simParam`（含 `rena:paramName` / `rena:paramType` / `rena:paramUnit` / **`rena:paramIsActor`（`true`/`false`，`v0.10.5` `#140` 新增显式声明该参数是否为动作实施主体）** 与离散域 `rena:domainValues` 或连续区间 `rena:domainMin`/`rena:domainMax`/`rena:domainStep`）、`rena:precondition`、`rena:simEffect`（支持 `set_property` / `set_scalar` / `set_routes_from_status` / `jump_stock` / `record_report`）、`rena:order` 与 `rena:visibility`（可配 `rena:witness`）；
- 加载期与 `rena:parameterShape` 执行闭合校验；允许与 `rena:updateTemplate` 或 `rena:functionRule` 并存（仅声明 `rena:simulationFacet` 而不含执行体时，`POST /dataset/{ds}/action` 显式拒绝零写入并返回 unsupported 错误）；`v0.10.5` `#140` 起，在 `plan`（`BeamHybridPlanner` 规划搜索前）阶段 `ActorDiscoveryContext` 按四级顺序推导主体（`ActionParamSpec.is_actor` / `rena:paramIsActor` → `Actor` 及 `rdfs:subClassOf*` / `cog:holder` → 首非原始类型实体参数 → `explicit_actors`）；当 `action_schemas` 非空但在当前世界视图匹配 `0` 个可发现主体实体时，搜索前 Fail-Closed 返回 HTTP `400`（`INVALID_SCHEMA: NoDiscoverableActor: ...`）。

### 2. 写 OAG tools 定义（oag-tools.ttl）

```turtle
PREFIX ex:  <http://example.org/>
PREFIX oag: <https://rena.dev/oag#>

# DataTool：参数化 SPARQL 查询（SELECT-only；$param 注入三道防线防注入）
ex:findPerson a oag:DataTool ;
    oag:name "findPerson" ;
    oag:description "按名字查人物及其关系" ;
    oag:sparql "SELECT ?p ?rel ?other WHERE { ?p <http://example.org/name> $name ; ?rel ?other }" ;
    oag:param [ oag:pname "name" ; oag:required true ] .

# LogicTool：声明 oag:sparql 允许 SELECT|CONSTRUCT|ASK（恰一声明——双/零声明装载即拒）
ex:personGraph a oag:LogicTool ;
    oag:name "personGraph" ;
    oag:description "人物认识子图" ;
    oag:sparql "CONSTRUCT { ?p <http://example.org/knows> ?o } WHERE { ?p <http://example.org/knows> ?o }" .

# ActionTool：委托 action 管线（actionTypeIri 必须指向 --actions-file 里的 ActionType）
ex:setStatus a oag:ActionTool ;
    oag:name "setStatus" ;
    oag:description "设置节点状态（业务写）" ;
    oag:actionTypeIri <http://example.org/action/SetNodeStatus> .
```

> 参数用 `oag:param [ oag:pname "name" ; oag:required true ]` 声明（占位符 `$name` 必须有对应声明，否则装载 fail-fast；`oag:ptype`/`oag:default` 可选）。**占位符在模板中不带引号**——字面量值渲染为完整 term（字符串自动带引号转义），IRI 渲染为 `<...>`。

> `oag:auditLevel` 可选，取值 `oag:off` / `oag:calls`（缺省 calls）；`oag:full` 归 v3——注册期直接拒绝（防静默错档）。

### 3. 起服务（挂载两个定义文件）

```bash
rena serve --storage disk --dir ./data --dataset-name default --port 3099 \
  --actions-file ./actions.ttl --oag-tools-file ./oag-tools.ttl
```

### 4. 装载示例数据

```bash
curl -X POST "http://localhost:3099/dataset/default/data?default" \
  -H "Content-Type: text/turtle" \
  --data-binary 'PREFIX : <http://example.org/>
:alice :name "Alice" ; :knows :bob . :bob :name "Bob" .'
```

### 5. 发现工具

```bash
curl -s http://localhost:3099/dataset/default/oag/tools
# → {"tools":[{name,kind(data|logic|action),description,params...},...]} 三件
```

### 6. 调用 DataTool —— 注意调用体是 {"params":{...}}（与 action 端点同契约）

```bash
curl -s -X POST http://localhost:3099/dataset/default/oag/tools/findPerson \
  -H "Content-Type: application/json" \
  -d '{"params":{"name":"Alice"}}'
# → sparql-results+json：一行 ?p=:alice ?rel=:knows ?other=:bob
```

### 7. 调用 LogicTool（CONSTRUCT → Turtle 文本；ASK → boolean JSON；SELECT 同 DataTool 链）

```bash
curl -s -X POST http://localhost:3099/dataset/default/oag/tools/personGraph \
  -H "Content-Type: application/json" -d '{"params":{}}'
# → Turtle 文本（:alice :knows :bob .）
```

### 8. 调用 ActionTool（业务写入，回执与 action 端点同构）

```bash
curl -s -X POST http://localhost:3099/dataset/default/oag/tools/setStatus \
  -H "Content-Type: application/json" \
  -d '{"params":{"node":{"@id":"http://example.org/alice"},"status":"active"}}'
# → {"exec_id":"urn:rena:action:exec/...","status":"Committed","edits_applied":1}
```

参数值经 JSON→Term 单源转换：IRI 用 `{"@id":"..."}`，字面量直接写值（受步骤 1 的 parameterShape 校验——缺参数/类型不符返回 422 结构化违例报告）。

### 9. 直接提交 action（不经 tools 面）

```bash
# 列出可用 ActionType（本地名 + 版本）
curl -s http://localhost:3099/dataset/default/action
# 本地名提交（歧义时用全 IRI：POST /dataset/default/action?actionType=<全IRI>）
curl -s -X POST http://localhost:3099/dataset/default/action/SetNodeStatus \
  -H "Content-Type: application/json" \
  -d '{"params":{"node":{"@id":"http://example.org/bob"},"status":"active"}}'
```

## 验证

| 步骤 | 断言 |
|---|---|
| 5 | tools 清单恰三件，kind 分别为 data/logic/action |
| 6 | SELECT 结果一行：`:alice :knows :bob` |
| 7 | Turtle 文本含 `:alice :knows :bob` |
| 8 | 回执 `status:"Committed"`、`edits_applied:1`；随后 `SELECT ?v WHERE { <…alice> <…status> ?v }` → `active` |
| 9 | 同 8；幂等重提交内容不膨胀（集合语义） |
| 审计 | `GRAPH <urn:rena:oag:audit>` 每次调用一条（工具名/参数摘要/durationMs）；`GRAPH <urn:rena:sys:audit>` ActionTool 另有一条同事务审计（quoted triple 记录编辑集）——用 `/dataset/default/sparql` 查这两个命名图 |

## 边界与排障

- **未装配对应文件**：兼容面 `oag`/`action` 端点 404（面禁用）；统一 `/mcp` 不挂载 `OagToolsPlugin`（`rena.oag.tools`），仅暴露 7 枚世界原语；兼容 `/dataset/{ds}/mcp` 的 `tools/list` 为空、调用返 `-32002`。
- **统一 `/mcp` `OagToolsPlugin` 桥接规则（`v0.10.4`）**：装配 `--oag-tools-file` 后，`rena.oag.tools` 自动将工具按**原始 `oag:name`** 接入统一 `/mcp`（禁止使用 `world_*` 保留前缀，冲突在启动期 fail-fast 报错）。工具默认归属 `Author` 档案，显式标注 `oag:perspectiveSafe true` 时下放至 `Agent` 档案可见；权限按 `DataTool`/`LogicTool -> Read`、`ActionTool -> Write` 并协同 `DEC-016`（`--auth-principal`、`X-Rena-MCP-Profile`）共同裁决。
- **未知工具 / 参数缺失**：HTTP 404 / 422（SHACL 结构化违例报告）；MCP 面 `-32601` / `-32602`。
- **LogicTool 恰一声明**：同时声明 `oag:sparql` 与 `oag:functionIri`（或都不声明）装载即拒；`oag:functionIri` 写面委托维持 400（文案指认替代面）。
- **`oag:full` 注册期拒绝**：审计档位仅 `oag:off`/`oag:calls` 可用（缺省 calls）。
- **参数注入三道防线**：字面量全转义 / IRI IRIREF 禁字符 fail-closed / 替换后整体再 parse——传 `"` 之类会被结构性转义为普通字符，不要试图绕过。
- **批量写**：不经 action 的批量装载走 `POST /dataset/{ds}/oag/bulk-insert`（单事务、32MB 上限、失败零残留）。

## 深入

- [API 参考](../api-reference.md) —— 端点与错误码速查
- [MCP 接入](./mcp-integration.md) —— 把同一 tools 面暴露给 MCP 客户端
- [api-reference §6](../api-reference.md) —— 端点与错误码速查
