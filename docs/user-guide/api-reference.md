# rena HTTP API 与 MCP 网关参考（v0.12.0）

> **入口架构说明**：
> - **自研统一网关（`rena-apiserver`）**：提供平台级 `/v1/*` GVR 动态路由、`GET /v1/openapi.json`（OpenAPI 3.1.0）、原生 **`/v1/datasets`** 数据集全生命周期控制面与进程级 Streamable HTTP **`POST|GET|DELETE /mcp`**，挂载遵循 **`rena-plugin/1`** 的插件（含 `rena.causal.branches` 的 `causal/v1/branches` **27 个 HTTP 操作**〔`0.12.0` 起附 `Deprecation: true` / `Sunset: v0.13.0` 响应头，推荐迁往 `/v1/datasets/{dataset}/lo/*`〕、`rena.lo` 的 `lo/v1` 活态本体操作 + 统一 `/mcp` **7 枚 `world_*` 黄金原语 + 14 枚 `lo_*` 活态本体工具** + `--oag-tools-file` 动态挂载的 `OagToolsPlugin`，受 `DEC-016` / `H-5` 三层权限裁剪约束）。契约真源见 [统一 API 与 MCP 网关标准](../02-design/api/rena-api-standard.md) 与 [插件标准](../02-design/rena-plugin-standard.md)。
> - **Fuseki 兼容协议面（默认挂载插件 `rena.compat.fuseki`）**：`/dataset/{ds}/*`、`/$/*`、`/ui` 由内置 `Compat` 插件提供，可通过 `--compat-fuseki=false` 卸载（卸载后 `/v1/datasets` 与 `causal/v1/branches` 仍完整在线）。`0.10.1`（含 `#90–#95` 与 `#100` W3C 2026-11 对齐）新增 `?profile=rena-physical-dataset/2`（RDF 1.2 导出）、`X-Rena-Transaction: atomic` 单事务原子更新、`/$/datasets/{ds}/rulesets*`（**SPARQL 1.2 RL** `application/sparql-rl`）只读评估、Service Description + `Link: rel="service-desc"`、GSP `HEAD`/缺失图 `404`/原子 `PUT`，以及 RDF 1.2 六格式 `; version=1.1|1.2|1.2-basic` 内容协商。传输与导出格式详见 [物理 dataset 传输](howto/physical-dataset-transport.md)。
>
> **三层隔离模型（`DEC-021`）与单 `v1` 主推荐入口（`#203`）**：网关与扩展插件统一遵循 **`Tenant -> Dataset -> Branch`**，以 `/v1/datasets` 统筹管理库生命周期，**主推荐快捷入口为 `/v1/datasets/{dataset}/{group}/*`**（如 `/v1/datasets/{dataset}/lo/{schema,awaken,ripple,feed,verify}` 与 `/v1/datasets/{dataset}/causal/*`，并在 `GET /v1/openapi.json` 标记 `x-rena-preferred-route: true`），同时保留 `/v1/api/{g}/{v}/datasets/{dataset}/...` 显式 GVR 路径 100% 兼容。W3C `/dataset/{ds}/*` 与 `/$/datasets/{ds}/rulesets*` 端点共享同一个 `DatasetRegistry`，零回归并存。

| 文档属性 | 值 |
|---|---|
| 适用版本 | **v0.12.0**（Living Ontology L2 统一演化内核，`ADR-017`：新增 `/admin/markings` RLS 策略隔离、`/solvers` 与 `/evolve` 混合演化、`/bottleneck` MUS 割集与 `/explorer:simulate`、`rena-explorer/1`、`/ledger*` 与 `/proposals/epoch*` 非回溯演进；完成 `D2-B` 一步净身，`rmeta.ttl` v2 收敛为 `36` 词项，移除 `/lo/retcon` 与 `lo_retcon`，`lo_*` MCP 工具收敛为 **14 枚**；合入亿级 `bulk-load v8` 冲刺与冷缓存 2-bit CLOCK 调优） |
| 文档定位 | 用户文档·HTTP API 与 MCP 网关参考（**对外摘编版**） |
| 真源指针 | **统一网关真源 = [rena-api-standard.md](../02-design/api/rena-api-standard.md)；Fuseki 兼容协议 = 本页 §1–§6 与 W3C SPARQL 1.2 / GSP / SHACL 1.2 规范** |

> rena 默认挂载 Apache Jena Fuseki 协议兼容层（`rena.compat.fuseki`），SPARQL Query/Update、Graph Store Protocol、SHACL 端点对齐 Fuseki 与 W3C 2026-11 语义。客户端迁移时可将 baseURL 设为 `http://host:3030/dataset`。

---

## 0.10.1 W3C 2026-11 对齐升级与客户端适配提示（面向早期消费方）

> 从早期 `0.10.0` / `0.10.1` 候选接入或基于 Fuseki 脚本升级时，以下协议对齐项会直接影响客户端分支逻辑，请务必按表核对适配：

| 变更面 | 旧行为 | `0.10.1`（`#100` W3C 2026-11 对齐）现行行为 | 消费方适配建议 |
|---|---|---|---|
| **GSP 缺失具名图** | `GET ?graph=` 返 `200` + 空体；`DELETE ?graph=` 返 `204` | `GET` / `HEAD` / `DELETE /dataset/{ds}/data?graph=<uri>` 对不存在具名图返回 **`404 Not Found`**（已有空图仍 `GET/HEAD 200`、`DELETE 204`；`?default` 恒存在） | 以 `DELETE ?graph=<g>` 清理未知图的幂等逻辑须接受 `204` 与 `404`（或先 `HEAD` 探测）；以空体 `GET` 判图不存在改按 `404` 判定 |
| **无参 `GET /sparql\|query`** | 缺失 `?query=` 时返 `400` | 完全不带 `query` 参数的 `GET /dataset/{ds}/sparql` 与 `GET /dataset/{ds}/query` 返回 **`200`** + 按 `Accept` 协商的 **Service Description**（默认 `text/turtle`）；`/sparql`、`/query`、`/update` 响应携带 `Link: </dataset/{ds}/service-description>; rel="service-desc"`（显式空 `?query=` 仍返 `400`） | 此前通过无参 `GET /sparql` 报 `400` 做探活的脚本，请改用 `GET /$/ping`（或 `/dataset/$/ping`）或带明确 `?query=` |
| **`text/csv` 出口格式** | IRI 带 `<...>`、字面量带 `@lang`/`^^<dt>` 后缀 | 对齐 W3C SPARQL 1.2 CSV 规范：输出**裸 IRI**（无 `<...>`）与**裸字面量词法值**（不含 `@lang` / `^^<dt>`；blank node 带 `_:`；triple term 回退 TSV 词法） | 若下游解析器依赖数据类型或语言标签后缀，请改用 `Accept: text/tab-separated-values`、`application/sparql-results+json` 或 `application/sparql-results+xml`（`its:version="2.0"`） |
| **SPARQL 1.2 RL 关键字与字段** | `NOT DATA` / `WHERE DATA`，只读评估响应 `negativeGuards[].dataOnly` | 关键字更名为 **`NOT GROUND`** / **`WHERE GROUND`**，新增 `GROUP` 聚合与 `application/sparql-rl`；`ProofPath` 中 `negativeGuards[]` 字段同步更名为 **`groundOnly`** | 请规则作者与消费端将 `NOT DATA`/`WHERE DATA` 迁移为 `NOT GROUND`/`WHERE GROUND`，解释面板读取 `negativeGuards[].groundOnly` |
| **版本协商与原子 `PUT`** | 仅基础格式协商，GSP `PUT` 逐 op 提交 | `Content-Type`/`Accept` 支持 `; version=1.1\|1.2\|1.2-basic`，不兼容降级或 JSON-LD 1.1 遇 triple term 显式返 **`406`**；`PUT /data` 升级为**单事务原子替换** | 需要严控 1.1/Basic 互操作的客户端显式附 `; version=`，并正确处理 `406`；`PUT` 失败无需再自行做半清空补偿 |

---

## 0. 认证

启用 Basic auth（CLI `--auth USER:PASS` 或 `--auth-file`）后，**除探活端点外全端点受保护**：

```bash
curl -u user:pass http://127.0.0.1:3030/dataset/default/query?query=...
```

- 认证失败：**401** + `WWW-Authenticate: Basic realm="rena"`（RFC 7617）；
- 豁免端点（无需凭证）：`GET /v1/health`、`GET /$/health`、`GET /$/ping`、`GET /dataset/$/ping`；
- **`DEC-016` 主体分类与三层 `/mcp` 档案裁剪**：`--auth-file` 支持四段/五段形态（`[TENANT:]USER:PHC:PRINCIPAL:MAX_PROFILE`），并可通过 `--auth-principal "[tenant:]user=principal[:max_profile]"` 为账号声明 `autonomous_agent` / `human_author` / `trusted_platform_proxy` / `system_admin` 及最高档案 `agent` / `author` / `admin`（未声明账号默认 fail-closed 为 `autonomous_agent:agent`）。调用统一 `/mcp` 时可通过 `X-Rena-MCP-Profile` 请求降档（按 `min(credential_max, requested)` 单调夹紧），`trusted_platform_proxy` 还可携带 `X-Rena-On-Behalf-Of` 声明受托终端主体；
- 可选纵深：per-dataset ACL（`--acl-file`，未匹配即拒 403）与限流（`--rate-limit`，超限 429 + `Retry-After`）。

CORS 全端点默认开启（`Access-Control-Allow-Origin: *`，预检放行）——浏览器端 SPARQL 客户端（Yasgui 等）可直连。

---

## 0A. 自研统一 API 与 MCP 网关（`rena-apiserver`）

基于 Kubernetes API Machinery 思路设计的统一网关（`rena-api/1`）：所有扩展能力只需向 `PluginRegistry` 注册一条 `OperationSpec`，即同时获得 **RESTful GVR HTTP 路由** 与 **Streamable HTTP MCP 工具**。即便启动时指定 `--compat-fuseki=false` 卸载 Fuseki 兼容层，以下入口仍保持在线。

### 1) 平台控制面、原生 `/v1/datasets` 与统一 MCP 入口

| 方法 | 路径 | 用途（同源 MCP 工具） |
|---|---|---|
| `GET` | `/v1/health` | 统一网关健康检查（免认证） |
| `GET` | `/v1/plugins` | 发现当前已挂载插件（`Capability` / `Extension` / `Compat`，含版本与能力标签） |
| `GET` | `/v1/api` | 列出所有活跃 GVR API 组与版本（如 `causal/v1`） |
| `GET` | `/v1/api/{group}/{version}` | 查询指定组/版本下的资源类型与操作清单 |
| `GET` | `/v1/openapi.json` | 动态生成平台 **OpenAPI 3.1.0** 规范（涵盖控制面、扩展插件与错误码模式） |
| `GET` | `/v1/datasets` | 列出可见已注册 `Dataset`（`world_dataset(action="list")`，`Read` 权限按库过滤） |
| `POST` | `/v1/datasets` | 创建数据集（`world_dataset(action="create")`，请求体 `{"name", "dbType"?, "unionDefaultGraph"?}`，`Admin`） |
| `GET` | `/v1/datasets/{dataset}` | 查询单库元数据与 `active_branches`（`world_dataset(action="get")`，不存在返 `404`） |
| `DELETE` | `/v1/datasets/{dataset}` | 注销/删除指定 `Dataset` 并落盘墓碑（`world_dataset(action="delete")`，`Admin`） |
| `POST` | `/v1/datasets/{dataset}/compact` | 触发单库存储整理/checkpoint（`world_dataset(action="compact")`，`Admin`） |
| `POST` | `/v1/datasets/{dataset}/backup` | 触发 `.rnbk` 在线备份（`world_dataset(action="backup")`，`Admin`，非 leader 返 `409`） |
| `ANY` | `/v1/api/{group}/{version}/{*tail}` | GVR 动态路由器；支持 `/datasets/{dataset}/...`（省略指已注册 `default`；未注册库 Fail-Closed `404`） |
| `POST\|GET\|DELETE` | `/mcp` | 进程级 Streamable HTTP MCP 网关（`rmcp 3.12.0`）：**7 枚 `world_*` 黄金原语**（`world_dataset` + `world_context` / `world_stage` / `world_rehearse` / `world_commit` / `world_plan` / `world_timeline`）+ **14 枚 `lo_*` 活态本体工具**（`lo_schema` / `lo_awaken` / `lo_ripple` / `lo_refs` / `lo_commit` / `lo_reconcile` / `lo_feed` / `lo_verify` / `lo_evolve` / `lo_bottleneck` / `lo_explorer_simulate` / `lo_admin_markings` / `lo_ledger` / `lo_epoch_proposal`，默认挂载 `rena.lo`；`0.12.0` `D2-B` 已物理移除 `lo_retcon`）及按 `--oag-tools-file` 经 `OagToolsPlugin`（`rena.oag.tools`）以原始 `oag:name` 桥接的 OAG 工具（受 `DEC-016` / `H-5` 档案夹紧约束） |

### 2) `causal/v1/branches` 全量 27 个 HTTP 操作（插件 ID：`rena.causal.branches`）

> 隔离与解耦规则：`ResourceScope::Both`——同时支持 `/v1/api/causal/v1/datasets/{dataset}/branches...` 与省略 `/datasets/{dataset}` 指向已注册 `default` 库的简写；显式指定不存在 `{dataset}` 或 `default` 已删除时，一律 Fail-Closed 返回 `404 NOT_FOUND`。27 个 HTTP 操作与统一 `/mcp` 的 6 枚世界原语（`world_context` / `world_stage` / `world_rehearse` / `world_commit` / `world_plan` / `world_timeline`）解耦协同；默认配额为每库 `64` 活跃分支、每分支 `256` 活跃提案、单次因果载荷 `2 MiB`（`--max-causal-payload-bytes`）。

| 操作 ID | HTTP 方法与子路径 | ACL 档 | 对应 MCP 原语 / 说明 |
|---|---|---|---|
| `causal.v1.branches.init` | `POST /branches` | Write | `world_commit` / 在目标 `Dataset` 初始化因果分支（支持 `turtle` / `draft` / `narrative` / `inherit_default_graph`） |
| `causal.v1.branches.list` | `GET /branches` | Read | `world_context` / 列出目标 `Dataset` 下的活跃分支 |
| `causal.v1.branches.get` | `GET /branches/{branch}` | Read | `world_context` / 读取分支当前快照（有效 CoW 三元组、时间、事件与 `head_digest`） |
| `causal.v1.branches.delete` | `DELETE /branches/{branch}` | Write | `world_commit` / 删除分支（有子分支仍引用冻结基图时受引用计数保护） |
| `causal.v1.branches.fork` | `POST /branches/{branch}/fork` | Write | `world_commit` / 零拷贝 CoW 分叉并行分支并写入 W3C `PROV-O` 血缘 |
| `causal.v1.branches.context` | `POST /branches/{branch}/context` | Read | `world_context` / 纯图 PPR 检索与视角遮蔽（`PerspectiveSpec`，`<= 200` 节点） |
| `causal.v1.branches.stage` | `POST /branches/{branch}/stage` | Write | `world_stage` / 校验角色揭示声明、无神谕诊断与可选 `:quarantine` 局部接纳 |
| `causal.v1.branches.sparql` | `POST /branches/{branch}/sparql` | Read | `world_context` / 在分支 CoW 叠加视图（含默认图投影）执行只读 SPARQL SELECT |
| `causal.v1.branches.actor_view` | `GET /branches/{branch}/actors/{actor}/view` | Read | `world_context` / 投影指定角色的四值认知非干涉视图 |
| `causal.v1.branches.actor_actions` | `GET /branches/{branch}/actors/{actor}/actions` | Read | `world_context` / 枚举分支上对角色动态有效的 grounded 动作候选 |
| `causal.v1.branches.rehearse` | `POST /branches/{branch}/rehearse` | Read | `world_rehearse` / 非破坏性反事实排演与策略建议（不推进分支状态） |
| `causal.v1.branches.step` | `POST /branches/{branch}/step` | Write | `world_commit` / 执行受 `expected_head` CAS 保护的原子动作推进 |
| `causal.v1.branches.plan` | `POST /branches/{branch}/plan` | Read | `world_plan` / 运行混合因果搜索（Beam/MCTS）定位目击者、瓶颈核或临界分岔 |
| `causal.v1.branches.audit` | `POST /branches/{branch}/audit` | Read | `world_rehearse` / 结合实时认知与存量状态审计候选声明与资源断言 |
| `causal.v1.branches.mutate` | `POST /branches/{branch}/mutate` | Write | `world_commit` / 应用增量三元组、属性、叙事演化 mutation 与已验证机制补丁（CAS） |
| `causal.v1.branches.patch_validate` | `POST /branches/{branch}/patches/validate` | Read | `world_rehearse` / 在沙箱对 Tier-2 `MechanismPatch` 运行 3 阶段合法性校验 |
| `causal.v1.branches.patch_promote` | `POST /branches/{branch}/patches/promote` | Write | `world_commit` / 批准并原子提升已验证 Tier-2 `MechanismPatch`（CAS） |
| `causal.v1.branches.revert` | `POST /branches/{branch}/revert` | Write | `world_commit` / 按 `CommitChassis` `exec_id` 原子撤回分支上的单次历史提交 |
| `causal.v1.branches.merge` | `POST /branches/{branch}/merge` | Write | `world_commit` / 将分叉源分支规范合并回目标分支（`FastForward` / `CommutativeFastRebase` / `Resimulated`） |
| `causal.v1.branches.proposals.submit` | `POST /branches/{branch}/proposals` | Write | `world_stage` / 在持久 `:proposals` 账本提交 `Draft` 提案或推进 `Verify`/`Rehearse`/`Reverify`（8 态流） |
| `causal.v1.branches.proposals.decide` | `POST /branches/{branch}/proposals/{proposal_id}/decide` | **Admin** | `world_commit` / 单 `cas_lock` 下执行提案 `Approve` / `Reject` / 原子 `Commit`（仅 Admin） |
| `causal.v1.branches.proposals.query` | `GET /branches/{branch}/proposals` | Read | `world_timeline` / 查询持久 `:proposals` 账本记录（支持按 `anchored_at` 惰性 `Stale`/`Expired` 投影） |
| `causal.v1.branches.view` | `POST /branches/{branch}/view` | Read | `world_timeline` / 生成无侧信道视角投影（支持 `Reader` `reveal_cursor` 重放、`Actor` 与 `Omniscient` 三视角） |
| `causal.v1.branches.quota.get` | `GET /branches/quota` | Read | `world_dataset` / 查询单库因果分支 / 提案 / 载荷配额策略 |
| `causal.v1.branches.quota.set` | `PUT /branches/quota` | Write | `world_dataset` / 更新单库因果分支 / 提案 / 载荷配额上限 |
| `causal.v1.branches.gc_all` | `POST /branches/gc` | Write | `world_dataset` / 按 `anchored_at` 对全库各分支 `:proposals` 账本执行确定性过期/清理 |
| `causal.v1.branches.gc_branch` | `POST /branches/{branch}/gc` | Write | `world_dataset` / 按 `anchored_at` 对指定单分支 `:proposals` 账本执行确定性过期/清理 |

完整载荷结构与 `rena-narrative-world/1` 推演教程见 [ON-HDS 世界因果引擎指南](world-causal-engine.md) 与 [插件开发指南](howto/plugin-development.md)。

### 3) `lo/v1` 活态本体 L2 操作与 14 枚 MCP 工具（插件 ID：`rena.lo`）

> 主推荐单 `v1` 快捷入口为 **`/v1/datasets/{dataset}/lo/{op}`**（在 `GET /v1/openapi.json` 标记 `x-rena-preferred-route: true`，同时兼容显式 `/v1/api/lo/v1/datasets/{dataset}/...`）；启用 `--auth` 后非豁免调用方须显式携带 `caller_scope_actor`（`H-5` Fail-Closed，缺失返 `403`）。`0.12.0`（`#220` `D2-B`）已物理移除 `rmeta:Audience`、`setup/payoff/Commitment`、`tensionCharge/drift`、`dormancyWindow`（替换为 `stalenessWindow`）及 `POST /lo/retcon`（返 `404`）/`lo_retcon`。

| 操作面 | 主推荐 HTTP 入口 | 同源 MCP 工具 | 说明 |
|---|---|---|---|
| Schema / 唤醒 / 涟漪 / 验真 / 喂入 | `GET/POST /v1/datasets/{dataset}/lo/{schema,awaken,ripple,verify,feed}` | `lo_schema`、`lo_awaken`、`lo_ripple`、`lo_verify`、`lo_feed` | `OP1` 默认正典真值、`staleness_weight` / `staleness_gain`、L0/Pass-2 四通道反证、`H-5` 作用域裁剪（`Agent` 档可见） |
| 分叉引用 / 提交 / 对账 | `GET/POST/DELETE /v1/datasets/{dataset}/lo/{refs,commit,refs/canonical:reconcile}` | `lo_refs`、`lo_commit`、`lo_reconcile` | Mode U/R、Ref 分叉提交/对账及 `reclassify_assertions_to_belief` 断言重分类；`lo_commit`/`lo_reconcile` 仅 `Author` 档可见（`Agent` 隐藏） |
| 混合演化 / 瓶颈割集 / 探索器沙盒 | `GET/POST /v1/datasets/{dataset}/lo/{solvers,evolve,bottleneck,explorer:simulate}` | `lo_evolve`、`lo_bottleneck`、`lo_explorer_simulate` | Super-Dense 离散/连续混合时钟、MUS / Dominator Cut 五路诊断、`rena-explorer/1` 五门禁只读沙盒（`Agent` 档按权限可见） |
| Mandatory Marking / RLS 策略 | `GET/PUT/PATCH /v1/datasets/{dataset}/lo/admin/markings` | `lo_admin_markings` | 强制视图隔离策略与 `--auth-markings`；仅 `Admin` 档可见 |
| 持久稀疏账本 / 非回溯纪元提案 | `GET/POST /v1/datasets/{dataset}/lo/{ledger,ledger/receipts,ledger:reconcile,proposals/epoch*}` | `lo_ledger`、`lo_epoch_proposal` | Quine–Duhem 残差对账与 `SchemaEpoch N+1` 留出验证/审批演进（`Agent` 仅 `query`/`list`/`get`，`approve`/`reject` 锁 `Admin`） |

完整字段与动态模式可通过 `GET /v1/openapi.json` 获取，契约真源见 [统一 API 与 MCP 网关标准](../02-design/api/rena-api-standard.md)。

---

## 1. 端点速查表

> 注：下表 Endpoints 由内置 `Compat` 插件 `rena.compat.fuseki` 默认挂载（`--compat-fuseki=true`）；若启动参数显式关闭 `--compat-fuseki=false`，下表旧兼容端点将全部撤下，仅保留上节 `## 0A` 的 `/v1/*` 与 `/mcp`。

| 方法 | 路径 | 用途 | 成功码 |
|---|---|---|---|
| GET / POST | `/dataset/{ds}/query`（别名 `/dataset/{ds}/sparql`） | SPARQL 查询（SELECT/ASK/CONSTRUCT/DESCRIBE）；**无 `query` 参数的 `GET` 返回 Service Description** | 200 |
| GET | `/dataset/{ds}/service-description` | SPARQL 1.2 Service Description 文档（RDF 1.2 六格式协商，默认 `text/turtle`） | 200 |
| GET / POST | `/dataset/{ds}/query?...&explain=true` | 查询计划导出（不执行） | 200 |
| POST | `/dataset/{ds}/update` | SPARQL Update（INSERT/DELETE/LOAD/CLEAR 等；支持 `using-graph-uri` 与 `X-Rena-Transaction: atomic`） | 204 |
| GET/HEAD/PUT/POST/DELETE | `/dataset/{ds}/data` | Graph Store Protocol 图读写（`HEAD` 支持；缺失具名图 `GET`/`HEAD`/`DELETE` 返 `404`；`PUT` 单事务原子替换） | 200/201/204 |
| POST | `/dataset/{ds}/shacl` | SHACL 校验（含 `sh:condition`、NodeExpr、Inference Rules；`q` 值协商） | 200（合规）/ 422（违例） |
| POST / GET | `/$/datasets/{ds}/rulesets` | 注册 / 列出 **SPARQL 1.2 RL** 规则集（支持 JSON 与 `application/sparql-rl`） | 201 / 200 |
| GET / PUT / DELETE | `/$/datasets/{ds}/rulesets/{id}` | 读取 / 创建或覆写 / 注销单条 SPARQL 1.2 RL 规则集 | 200 / 201 / 204 |
| POST | `/$/datasets/{ds}/rulesets/{id}/evaluate` | 严格只读快照评估规则集与 `ProofPath`（`negativeGuards[].groundOnly`） | 200 |
| GET | `/dataset/{ds}/explain?s=&p=&o=` | 派生三元组证明链查询（RDF-star Turtle；只读重建，零写事务） | 200 |
| GET | `/$/ping`、`/$/health`、`/dataset/$/ping` | 进程探活 | 200 |
| GET | `/$/ready` | 数据就绪 | 200 / 503 |
| GET | `/$/server` | 服务信息（版本/数据集） | 200 |
| GET | `/$/metrics` | Prometheus 指标 | 200 |
| GET / POST | `/$/datasets`（别名 `/dataset/$/datasets`） | 列库 / 动态建库 | 200 |
| DELETE | `/$/datasets?dbName=X` | 删库（注册摘除） | 200 |
| POST | `/$/datasets/{ds}/compact` | 存储整理 | 200 |
| POST | `/$/datasets/{ds}/backup?to=<文件名>` | 在线快照备份（Admin 档；`to=` 仅文件名白名单 `[A-Za-z0-9._-]` 落 `--backup-dir` 内；未配 `--backup-dir` → 503；集群限 leader——非 leader 409 NotLeader 带 hint；恢复走 `rena restore` 离线 CLI） | 200 |
| GET | `/$/cluster/status` | 集群观测（`nodeId`/`voters`/各 dataset 组 `role`·`isLeader`·`term`·水位；Admin 档，未启用集群 404） | 200 |
| POST | `/$/cluster/members` | 集群成员变更 | 200 |
| POST | `/cluster/internal/msg/{dataset}` | 集群内部 raft 消息注入（`X-Cluster-Secret` 头校验，非用户面；secret 不符 401） | 200 |
| GET | `/dataset/{ds}/ec/intervals` | Event Calculus fluent 区间列举（`?scenario=<iri>` 叠加假设分支读） | 200 |
| GET | `/ui` | Web 控制台（含 `#panel=workbench` 在内的 8 面板控制台：`Dashboard` / `Query` / `Explore` / `SHACL` / `Data` / `Workbench` / `Datasets` / `Health`） | 200 |
| POST | `/dataset/{ds}/agent/sessions`（及 `/agent/*` 族 10 条） | Agent 机制层协同（§6A） | 200/201/204 |
| POST/GET/DELETE | `/dataset/{ds}/mcp` | Fuseki 兼容层 OAG MCP（**已标废弃**：含 `Deprecation`/`Link`/`X-Rena-Deprecated` 头，推荐统一 `/mcp`，§6B） | 200/202/404 |
| GET（WS） | `/dataset/{ds}/agent/stream` | WebSocket streaming 单跳邻域（§6C） | 101 |
| POST | `/dataset/{ds}/action/revert?exec=<iri>` | Action 撤销（链一致性校验——被后续写覆盖 409 冲突清单） | 200 |
| POST | `/dataset/{ds}/action/batch` | Action 批量提交（JSON 数组，逐 action 单事务，`failFast` 可配） | 200 |
| POST / DELETE | `/dataset/{ds}/scenario?name=<iri>` | `scenario` CoW 假设分析（**已标废弃**：返回 `Deprecation`/`Link`/`X-Rena-Deprecated` 头，推荐迁移至 `causal/v1/branches`） | 201 / 200 |
| POST | `/dataset/{ds}/scenario/merge` | `scenario` 三方合并回主图（**已标废弃**，冲突 409 清单） | 200 |

运维语义（探针区别、checkpoint、备份、护栏）见本目录 `operations.md`；集群模式部署/读写语义（leader 写、NotLeader 重试、follower eventual 读）见 `deployment.md` 场景六。

---

## 2. SPARQL 查询：`/dataset/{ds}/query`（别名 `/dataset/{ds}/sparql`）

**请求形态**：

- `GET /dataset/{ds}/query?query=<URL 编码的 SPARQL>`（支持 `default-graph-uri` / `named-graph-uri` 协议选图，优先级低于显式 `FROM` / `FROM NAMED`）；
- `GET /dataset/{ds}/sparql` 或 `GET /dataset/{ds}/query` **完全不带 `query` 参数**时，返回 `200` + 按 `Accept` 协商的 **Service Description** RDF 图（默认 `text/turtle`，等同 `GET /dataset/{ds}/service-description`；带空 `?query=` 仍返 `400`）；
- `POST`，`Content-Type: application/sparql-query`（体 = SPARQL 文本）或
  `application/x-www-form-urlencoded`（字段 `query=<URL 编码>`）——均支持 `; version=1.1|1.2|1.2-basic` 参数（与查询体内 `VERSION` 声明协同执行 `SparqlVersionProfile` 门控；非法 `; version=` 或 `1.2-basic` 含 triple term → `400`）。
- 响应头统一携带 `Link: </dataset/{ds}/service-description>; rel="service-desc"`。

**Accept 协商简表（支持 `; version=1.1|1.2|1.2-basic` 参数）**：

| 查询类型 | 可接受类型 | 缺省（无 Accept） |
|---|---|---|
| SELECT / ASK | `application/sparql-results+json`（triple term 递归编码为 `{"type":"triple","value":{...}}`，方向标签附 `"its:dir":"ltr\|rtl"`）、`application/sparql-results+xml`（根元素携带 `its:version="2.0"` + `its:dir` + `<triple>`）、`text/csv`（**W3C 1.2 裸输出**：IRI 不带 `<...>`、字面量不含 `@lang`/`^^<dt>`，triple term 回退 TSV 词法）、`text/tab-separated-values`（保留 `<...>` / `@lang--dir` / `^^<dt>` / `<<( )>>`） | JSON |
| CONSTRUCT / DESCRIBE / Service Description | **RDF 1.2 六格式**：`text/turtle`、`application/n-triples`、`application/rdf+xml`（支持 `rdf:parseType="Triple"` / `its:dir` / `its:version="2.0"`）、`application/ld+json`（支持 `@direction`，遇 triple term 返 **`406`**）、`application/trig`、`application/n-quads`（均支持 `; version=1.1\|1.2\|1.2-basic`） | Turtle |

Accept 存在但无可接受类型（含显式 `q=0`），或结果含 triple term / `@lang--dir` 而客户端以 `; version=1.1` / `1.2-basic` 请求降级表示（或请求 `application/ld+json` 输出 triple term）→ **406 Not Acceptable**（协商先于执行，绝不静默丢弃三元组项或方向信息）。

**示例 1——SELECT（GET + 缺省 JSON）**：

```bash
curl -s -G 'http://127.0.0.1:3030/dataset/default/query' \
  --data-urlencode 'query=PREFIX ns: <https://novelos.dev/ns/> SELECT (COUNT(*) AS ?c) WHERE { ?s a ns:Character }'
```

实测（节选）：

```json
{ "head": { "vars": [ "c" ] },
  "results": { "bindings": [
    { "c": { "datatype": "http://www.w3.org/2001/XMLSchema#integer",
             "type": "literal", "value": "12" } } ] } }
```

**示例 2——CSV 出口 + POST form**：

```bash
curl -s -X POST 'http://127.0.0.1:3030/dataset/default/query' \
  -H 'Content-Type: application/x-www-form-urlencoded' \
  -H 'Accept: text/csv' \
  --data-urlencode 'query=SELECT ?s WHERE { ?s a <https://novelos.dev/ns/Character> } LIMIT 2'
```

**计划导出**：追加 `explain=true`（GET 参数或 POST form 字段）返回 JSON 计划树（不执行查询）；
`explain=true&analyze=true` 额外执行并返回运行时统计（`score_calls` 等）。

**错误码要点**：语法错/不支持特性/资源护栏超限（墙钟、行配额、EXISTS 预算、深度预算）→
**400**（护栏文案如 `查询超墙钟上限 5000ms，服务端终止`）；求值错误 → 500（响应体带
`traceId=`）；dataset 不存在 → 404；协商失败 → 406。

---

## 2A. 扩展函数（property function）与时态/自演化查询

BGP 谓语位写 rena 扩展 IRI 即触发表值算子；`?rena_score` 为约定输出变量名（须在
SELECT 显式投影）。形态不符一律**零行**（fail-closed，不报错不回退）。

| 函数 | 形态 | 说明 |
|---|---|---|
| `rena:knn` | `?node rena:knn "v1,v2,...\|k"` | 向量精确 kNN（暴力基线；`?rena_score` = 欧氏距离，升序） |
| `rena:knn_ann` | `?node rena:knn_ann "v1,...\|k\|ef?"` | 向量近似 kNN（HNSW，ef 缺省 300；同上） |
| `rena:ppr` | `?node rena:ppr "seed1,...\|damping?\|preds?"` 或 `"?seedVar\|damping?\|preds?"` | Personalized PageRank（归一分降序；第三段谓语白名单可选；`v0.10.5` `#138` 新增 `?seedVar` 管道算子 `PprPipe`，在单请求内把前序 `knn_ann` 等产出变量作为种子流式传入 PPR） |
| `rena:score` | `?node rena:score "model@version"` | 神经打分（需 `--scorer-provider` 装配；未注册 400 不静默） |
| `rena:bestCandidate` | `?obj rena:bestCandidate "S_IRI\|P_IRI"` | **自演化置信度查询**：挂 `oag:confidence` 注解的候选值中取最高分单行，`?rena_score` = confidence |

**自演化 v1（多候选不覆盖 + 置信度 + 时态）**——LLM/多信源写入同一谓语的多候选值
不互相覆盖，各自挂置信度与生效区间（RDF 1.2 annotation 语法 `{| |}`）：

```turtle
PREFIX oag: <https://rena.dev/oag#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
:alice :age 25 {| oag:confidence 0.7 |} .
:alice :age 30 {| oag:confidence 0.9 |} .
:bob   :title "King"    {| oag:validFrom "2020-01-01T00:00:00"^^xsd:dateTime ;
                          oag:validUntil "2024-01-01T00:00:00"^^xsd:dateTime |} .
:bob   :title "Emperor" {| oag:validFrom "2024-01-01T00:00:00"^^xsd:dateTime ;
                          oag:validUntil "2030-01-01T00:00:00"^^xsd:dateTime |} .
```

取最高置信度候选（注意 `|` 是参数分隔符，IRI 本身不含 `|`）：

```sparql
PREFIX rena: <https://rena.dev/fn#>
SELECT ?obj ?rena_score WHERE {
  ?obj rena:bestCandidate "http://example/alice|http://example/age"
}
# → 单行：(30, 0.900000)。无任何注解候选 → 零行（不回退无置信度值）
```

当前有效值（时态区间 FILTER，半开 [from, until)）：

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX oag: <https://rena.dev/oag#>
SELECT ?o WHERE {
  ?r rdf:reifies <<( :bob :title ?o )>> ;
     oag:validFrom ?f ; oag:validUntil ?u .
  FILTER(?f <= "2022-06-01T00:00:00"^^xsd:dateTime
        && "2022-06-01T00:00:00"^^xsd:dateTime < ?u)
}
# → "King"（2025 年查则 → "Emperor"；区间外零行）
```

冲突检测模板（同 (s,p) 出现多候选——多信源分歧审查用）：

```sparql
SELECT ?s ?p WHERE {
  ?r rdf:reifies <<( ?s ?p ?o )>> ; oag:confidence ?c .
}
GROUP BY ?s ?p HAVING(COUNT(?o) > 1)
```

**Event Calculus 时态推理**——事件效应声明（谁在哪/持有什么/
状态如何随剧情变化）装载后，引擎物化 fluent 成立区间并支持时刻查询：

```turtle
PREFIX ec: <https://rena.dev/ec#>
# 事件：e1 在 t=100 使 (裴澈, 位于, 客栈) 成立；e2 在 t=250 使其终止
:e1 ec:happensAt 100 ;
    ec:initiates [ ec:fluentOf :裴澈 ; ec:prop :位于 ; ec:value :客栈 ] .
:e2 ec:happensAt 250 ;
    ec:terminates [ ec:fluentOf :裴澈 ; ec:prop :位于 ; ec:value :客栈 ] .
```

时刻查询（FILTER 位标量函数；`rena:holdsAt` 区间二分 O(log k)）：

```sparql
PREFIX rena: <https://rena.dev/fn#>
SELECT ?c WHERE {
  ?c a :Character .
  FILTER(rena:holdsAt(?c, :位于, :客栈, 200))
}
# → 裴澈（t=200 在区间 [100,250) 内成立；t=300 查则不在）
```

区间列举走专用端点（或 `rena:happenedBefore`/`rena:intervalOverlap` 辅助判定）：

```bash
curl -s 'http://127.0.0.1:3030/dataset/default/ec/intervals' \
     -G --data-urlencode 's=http://example/裴澈' \
     --data-urlencode 'p=http://example/位于'
# → {"fluents":[{"s":"http://example/裴澈","p":"http://example/位于",
#      "v":"http://example/客栈","intervals":[["100","250"]]}]}
#（s/p/v 为 IRI/词法串；时间以装载词法呈现，未终止区间第二端为 null）
```

要点与边界：时间支持 `xsd:dateTime`（无时区按 UTC）与数值轴两类，其他类型构建期
报错指认；同刻 initiates+terminates 同 fluent 按 terminates 优先（该瞬时不成立）；
EC 索引为查询期构建 + 写后世代对齐缓存（大批量事件图首查有构建成本）；scenario
假设分析 / weak-strong initiates / 增量物化归后续版本（P3）。

---

## 3. SPARQL 更新：`/dataset/{ds}/update`

**请求形态**：`POST`，`Content-Type: application/sparql-update`（体 = SPARQL Update 文本）
或 `application/x-www-form-urlencoded`（字段 `update=...`），均支持 `; version=1.1|1.2|1.2-basic`（非法或降级含禁止构造 → `400`）。支持 URL/Form 参数 `using-graph-uri` / `using-named-graph-uri`（与更新体显式 `USING` / `USING NAMED` / `WITH` 冲突或非法 IRI → `400`）。body 上限 2MB（超限 413）。

**成功响应：204 No Content**（携带 `Link: </dataset/{ds}/service-description>; rel="service-desc"`；不得以 200 硬断言）。

```bash
curl -s -X POST 'http://127.0.0.1:3030/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA { GRAPH <urn:example:notes> { <urn:t1> <urn:says> "hello" } }'
# → 204
```

支持 INSERT DATA（含 ground `<< s p o >>` reified 语句展开为 `rdf:reifies` + ground triple term） / DELETE DATA / DELETE-INSERT WHERE / LOAD（采用 RDF 1.2 Star 解析器族） / CLEAR / COPY / MOVE / ADD / DROP。
要点：

- **LOAD 白名单**：本地文件 LOAD 仅允许 `--load-root` 白名单目录内文件，越界 **403**；
  远程 http(s) LOAD 暂不支持（非 SILENT → 400）；
- **写原子性与单事务模式（`0.10.1` `#94`）**：缺省仍保持单写者串行 + 逐操作原子提交；显式携带请求头 `X-Rena-Transaction: atomic` 时整请求在单一内存叠加层与**单个 `WriteTx`** 内原子提交（任一操作失败零残留回滚），并支持 `X-Rena-Expected-Version: <u64>`（冲突返 **`409`**）与 `X-Rena-Shapes-Graph: <iri>`（可选 `X-Rena-Shapes-Target-Graph`，提交前 SHACL 违例返 **`422`** 零写入；未启用 atomic 携带上述头返 `400`）；
- dataset 不存在 → 404（先于语法解析）；
- **`DELETE WHERE` 简写形态的 GRAPH 块内仅支持三元组模板**（SPARQL 1.1 规范文法边界，
  非 rena 限制——Jena 同口径拒绝）：`DELETE WHERE { GRAPH <g> { { A } UNION { B } } }`
  → 400。需「图内多模式 OR 删除」时二选一：拆多条独立 `DELETE WHERE`，或用完整形态
  `DELETE { GRAPH <g> { ?s ?p ?o } } WHERE { GRAPH <g> { { A } UNION { B } } }`
  （WHERE 段为完整组模式，UNION/OPTIONAL 合法）。

---

## 4. 图存储（GSP）：`/dataset/{ds}/data`

```
GET|HEAD|PUT|POST|DELETE /dataset/{ds}/data?graph={uri}    （命名图）
GET|HEAD|PUT|POST|DELETE /dataset/{ds}/data?default        （默认图）
```

**请求 Content-Type（装载格式分派，大小写不敏感，支持 `; version=1.1|1.2|1.2-basic`）**：`text/turtle`、`application/n-triples`、
`application/n-quads`、`application/trig`、`application/ld+json`、`application/rdf+xml`、
RDFa——不识别 → **415**；不支持的 `; version=` 或 `1.2-basic` 含 triple term → **400**。**GET / HEAD 响应**按 Accept 协商 RDF 1.2 六格式（同 §2 表，缺省 Turtle，支持 `; version=1.1|1.2|1.2-basic`；不可接受、限制降级遇到 triple term/`@lang--dir` 或 JSON-LD 遇 triple term → **406**）。quad 格式载荷体内图名被目标参数覆盖。

**状态码与语义（W3C GSP 2026-11 对齐）**：

| 动词 | 成功码与语义 |
|---|---|
| PUT / POST 命名图 | **新建 201** / 已存在（并入或替换）**200**；**`PUT` 已升级为单事务原子替换**（`CREATE SILENT`/`CLEAR SILENT`/`INSERT DATA`，解析或任意步失败整请求零残留回滚） |
| PUT / POST 默认图 | 恒 **200**（`PUT` 同走单事务原子替换） |
| POST 空体 | 204 |
| DELETE | 已存在图成功 **204**（命名图摘除图目录，默认图保留槽位）；**不存在具名图返 `404`** |
| GET / HEAD | 图存在返回 **200** + 序列化图（`HEAD` 同状态与 `Content-Type` 头、空响应体）；**不存在具名图返 `404`**（`?default` 恒存在） |

**示例——写临时图、探测、读取、清理**（实测）：

```bash
# POST 写入命名图
curl -s -X POST 'http://127.0.0.1:3030/dataset/default/data?graph=urn:example:notes' \
  -H 'Content-Type: text/turtle' \
  --data-binary '<urn:t1> <urn:says> "hello" .'
# → 201

# HEAD 探测图存在性与协商类型
curl -sI 'http://127.0.0.1:3030/dataset/default/data?graph=urn:example:notes'
# → 200 Content-Type: text/turtle; charset=utf-8

# GET 读取（Turtle 缺省）
curl -s 'http://127.0.0.1:3030/dataset/default/data?graph=urn:example:notes'
# → <urn:t1> <urn:says> "hello" .

# GET 读取（N-Triples 协商）
curl -s 'http://127.0.0.1:3030/dataset/default/data?graph=urn:example:notes' \
  -H 'Accept: application/n-triples'

# DELETE 清理
curl -s -X DELETE 'http://127.0.0.1:3030/dataset/default/data?graph=urn:example:notes'
# → 204

# 再次 GET / HEAD / DELETE 不存在的具名图 → 404 Not Found
curl -s -o /dev/null -w '%{http_code}\n' 'http://127.0.0.1:3030/dataset/default/data?graph=urn:example:notes'
# → 404
```

---

## 5. SHACL 校验：`/dataset/{ds}/shacl`

**请求形态**：`POST /dataset/{ds}/shacl[?graph={uri}]`，`Content-Type: text/turtle | application/trig | ...`
（RDF 1.2 shapes 图，上限 8MB，超限 413）。全面覆盖 **SHACL 1.2 Core**（含 Shape 级 `sh:condition`）、**Node Expressions**、**SHACL-SPARQL** 与 **SHACL 1.2 Inference Rules**（`sh:TripleRule`、`sh:SPARQLRule`、`sh:SPARQLRuleTemplate`、`sh:baseGraph`、`sh:RuleSet`/`sh:hasRule`/`sh:includesRuleSet`、`sh:ruleProcessor`）。报告形态：**显式 `?format=turtle|json` 优先，未传 `?format=` 时按 `Accept` 标准 `q` 值降序与特异性协商兜底**（未知 `?format=` → `400`；`Accept` 显式 `q=0` 或无可匹配类型 → **`406`**；无 `Accept`/`*/*` 缺省 `application/sparql-results+json`）。

**状态码**：合规 → **200** + 报告体；违例 → **422** + 报告体（JSON 报告的
`head.conforms` 为扩展键）；Content-Type 不支持 → 415；shapes 解析失败 / 未知 `sh:ruleProcessor` / MalformedShape → 400；协商失败 → 406。

```bash
cat > shape.ttl <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
<#S> a sh:NodeShape ;
  sh:targetNode <https://novelos.dev/ns/iron-city/char/pei> ;
  sh:property [ sh:path <urn:nonexistent> ; sh:minCount 1 ] .
EOF
curl -s -X POST 'http://127.0.0.1:3030/dataset/default/shacl' \
  -H 'Content-Type: text/turtle' --data-binary @shape.ttl
```

实测（违例，HTTP **422**，节选）：

```json
{ "head": { "conforms": false, "vars": [ "focusNode", "resultPath", ... ] },
  "results": { "bindings": [ {
    "focusNode":  { "type": "uri", "value": "https://novelos.dev/ns/iron-city/char/pei" },
    "resultPath": { "type": "uri", "value": "urn:nonexistent" },
    "severity":   { "type": "uri", "value": "...#Violation" },
    "sourceConstraintComponent": { "type": "uri", "value": "...#MinCountConstraintComponent" } } ] } }
```

---

## 6. 管理/服务端点（`/$` 系列）

```bash
curl -s http://127.0.0.1:3030/$/ping      # {"status":"ok"}
curl -s http://127.0.0.1:3030/$/ready     # {"datasets":2,"ready":true}
curl -s http://127.0.0.1:3030/$/server
# → {"datasets":["default","test"],"name":"rena-fuseki","version":"0.12.0"}
curl -s http://127.0.0.1:3030/$/metrics | grep '^rena_' | head
```

**动态建库/删库**（别名 `/dataset/$/datasets`）：

```bash
# 建库——dbType 仅接受 rena-mem | rena-disk（旧值 mem|tdb2 一律 400）
curl -X POST 'http://127.0.0.1:3030/$/datasets?dbName=project-42&dbType=rena-disk'
# → 200 {"dbType":"rena-disk","name":"project-42"}

# 删库——disk 引擎数据目录保留（同名重建即恢复）
curl -X DELETE 'http://127.0.0.1:3030/$/datasets?dbName=project-42'
# → 200 {"deleted":"project-42"}
```

错误：缺参/非法名/未知 dbType/引擎不匹配 → 400；已存在 → 409；配额超限 → 429。

### 6.1 自定义 SPARQL 1.2 RL 规则集管理与只读评估（`/$/datasets/{ds}/rulesets*`）

全面对齐 W3C [sparql12-rl](https://www.w3.org/TR/sparql12-rl/)（WD `2026-11-26`，原 `shacl12-rules`）：支持 **`NOT GROUND` / `WHERE GROUND`**（替代旧 `NOT DATA`/`WHERE DATA`，移除 `FOR ?v IN <shape>`）、**`GROUP` 聚合**（`COUNT`/`MIN`/`MAX`/`SUM`）与 **`inScope` + `inUse`** 变量安全检查，持久化于系统图 `urn:rena:sys:rulesets:{ds}` 并通过 `AppState` 读穿缓存执行：

| 方法 | 路径 | 读写属性与说明 |
|---|---|---|
| `POST` | `/$/datasets/{ds}/rulesets` | Write 档；支持 JSON `{"id","srl","description?"}` 或 `Content-Type: application/sparql-rl` + `?id=<id>`；重名 `409`、语法/良构错 `400`、不可分层环返 `422` JSON `stratification_error` |
| `GET` | `/$/datasets/{ds}/rulesets` | Read 档；列出规则集元数据 |
| `GET` | `/$/datasets/{ds}/rulesets/{id}` | Read 档；返回单条规则集详情，支持 `Accept: application/sparql-rl` 源码文本或 JSON |
| `PUT` | `/$/datasets/{ds}/rulesets/{id}` | Write 档；创建（`201`）或覆写（`200`），支持 JSON 或 `application/sparql-rl` |
| `DELETE` | `/$/datasets/{ds}/rulesets/{id}` | Write 档；注销规则集并清理系统图与缓存（`204`/`404`） |
| `POST` | `/$/datasets/{ds}/rulesets/{id}/evaluate` | Read 档；严格只读快照评估（支持 `version` 钉扎票、`graph`/`defaultGraphs`、`includeProofs` 等，零写事务）；返回 `derived[]` 与 `ProofPath`（`negativeGuards[].groundOnly` 标志取代旧 `dataOnly`） |
| `GET` | `/dataset/{ds}/explain?s=&p=&o=` | Read 档；查询派生三元组 RDF-star 证明链（记录缺失时内存只读重建，零 `WriteTx`） |

---

## 6A. Agent 记忆与协同

> `/dataset/{ds}/agent/*` 端点族（10 条）+ MCP + WebSocket streaming——
> Agent-KG **机制层**。可选语义参考实现 append/recall 位于 `rena-agent-sdk`，
> 不作为数据库核心 HTTP 承诺。权限基线：Agent 只写 draft/session，正式知识须 promote 审批。

### 端点表（前缀 `/dataset/{ds}/agent`）

| 方法+路径 | 功能 | auth Op |
|---|---|---|
| POST `/agent/sessions` | `{agentId}` → 201 `{sessionId, snapshotVersion, ...}` | Read |
| GET `/agent/sessions/{sid}` | 会话机制元数据（session/agent/dataset/snapshotVersion/时间） | Read |
| POST `/agent/sessions/{sid}/refresh` | 重绑快照 → `{snapshotVersion}` | Read |
| POST `/agent/sessions/{sid}/resume` | 跨进程/跨节点重钉当前快照 → `resumed` + `drift` | Read |
| DELETE `/agent/sessions/{sid}` | 表摘除（204；session 图数据保留） | Read |
| GET `/agent/memory/context` | `?sessionId=&seed=&depth=&limit=`（钉扎快照 BFS） | Read |
| POST `/agent/memory/draft` | `{sessionId, commandId?, turtle}` → 201 `{draftGraph, count}` | Write |
| POST `/agent/promote` | `{sessionId, draftGraph, summary}` → 201 `{proposalId, state}` | Write |
| GET `/agent/proposals` | `?state=pending\|all` → `{proposals[]}` | Read |
| POST `/agent/proposals/{pid}/review` | `{decision: approve\|reject, ...}` → 200；`modify` 已移除，返回 400 | Write |

### 机制语义

- **context**：会话钉扎快照（disk = MVCC 版本冻结，refresh 显式重绑）上自 seed
  双向 BFS（depth ≤3、limit ≤10_000）；WebSocket neighborhood 在最新视图，共用同一 `neighborhood_bfs` 实现。
- **draft → promote**：draft 落 `urn:rena:agent:{ds}:draft:{agentId}:{commandId}`；
  Proposal 状态机 Pending→Executed/Rejected。`modify` 不属于终决机制：应用应
  reject + 修改 draft + 重新 submit。approve 单事务写 semantic + temporal + audit。
- **resume**：进程/节点重启后从 session 图恢复记录版本并重钉当前快照，`drift`
  诚实报告 recorded/current。

权限基线 `{ReadMemory, WriteDraft, WriteSession, SubmitPromote}`；Agent 不能直写
semantic 图。机制写端点 draft/promote/review 落 ToolCall 审计。应用需要 turn
append/recall 策略时使用可选 `rena-agent-sdk` 或自定义 schema + SPARQL。

```bash
# 会话 + context + 两段写最小闭环
curl -s -X POST :3030/dataset/default/agent/sessions \
  -H 'Content-Type: application/json' -d '{"agentId":"explorer"}'
# → {"sessionId":"s-1756...-0","snapshotVersion":7,...}
curl -s ':3030/dataset/default/agent/memory/context?sessionId=s-...&seed=urn:t:a&depth=1'
# → {"nodes":["<urn:t:a>","<urn:t:b>"],"edges":[["<urn:t:a>","<urn:t:p>","<urn:t:b>"]],"truncated":false}
curl -s -X POST :3030/dataset/default/agent/memory/draft \
  -H 'Content-Type: application/json' \
  -d '{"sessionId":"s-...","commandId":"c1","turtle":"<urn:t:x> <urn:t:p> 1 ."}'
# → 201 {"draftGraph":"urn:rena:agent:default:draft:explorer:c1","count":1}
curl -s -X POST :3030/dataset/default/agent/promote \
  -H 'Content-Type: application/json' \
  -d '{"sessionId":"s-...","draftGraph":"urn:rena:agent:default:draft:explorer:c1"}'
# → 201 {"proposalId":"urn:rena:agent:proposal:...","state":"pending"}
```

---

## 6B. MCP 端点（Fuseki 兼容层）

> **v0.10.4 废弃说明**：新集成请优先接入 `rena-apiserver` 统一网关 `POST|GET|DELETE /mcp`（内置 **7 枚黄金原语** + `--oag-tools-file` `OagToolsPlugin` 自动桥接 + `DEC-016` 权限裁剪）。兼容性端点 `POST|GET|DELETE /dataset/{ds}/mcp` 已标记废弃，所有 HTTP 响应自动携带 `Deprecation: true`、`Link: </mcp>; rel="successor-version"` 与 `X-Rena-Deprecated` 响应头（未设置 `Sunset` 头）。

`POST|GET|DELETE /dataset/{ds}/mcp`——rmcp 3.12.0 官方 SDK 的 Streamable HTTP
服务；包装 `--oag-tools-file` 的同一 registry/dispatch。POST 必须同时接受 JSON 与
SSE，Content-Type 必须 JSON，否则 406/415。

| 方法/method | 行为 |
|---|---|
| POST `initialize` | legacy session：SSE 响应 + `Mcp-Session-Id`；serverInfo.name=`rena-mcp` |
| POST `server/discover` | 无会话 JSON 响应，列支持版本与 tools capability |
| POST `tools/list` | 与 HTTP OAG registry 同源；未装配返回空表 |
| POST `tools/call` | 与 `/oag/tools/{name}` 共用 dispatch；未知工具/坏参数 -32602，未装配 -32002，工具执行失败 `isError:true` |
| GET | 按会话打开 SSE stream |
| DELETE | 带 session id 关闭会话，成功 202；旧 session 后续请求 404 |

`MCP-Protocol-Version` 当前接受 rmcp 已知的 2024-11-05 至 2026-07-28 五版；非法
头 400。Host 缺省仅 loopback，非 loopback 部署须 `--mcp-allowed-hosts`。审计
`toolType="mcp"`；未知工具/坏参数等请求级拒绝不入档。auth/ACL 为 Read 档。

```bash
curl -i -X POST :3030/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},
        "clientInfo":{"name":"example","version":"1"}}}'
# → 200 text/event-stream + Mcp-Session-Id；serverInfo.name=rena-mcp
curl -s -X POST :3030/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -H 'Mcp-Session-Id: <initialize 响应值>' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call",
       "params":{"name":"lookup","arguments":{"label":"alpha"}}}'
# → 200 {"result":{"content":[{"type":"text","text":"{...sparql-results+json...}"}],"isError":false}}
```

---

## 6C. WebSocket streaming

`GET /dataset/{ds}/agent/stream`——单跳邻域低延迟路径（WS upgrade 经 auth/ACL
层 GET → Read 档）。**仅二进制帧**，文本帧 → Error + close(1003)。

帧格式（大端）：`[magic u16 = 0x524E][type u8][txid u64][payload_len u32][payload JSON]`

| type | 名称 | 说明 |
|---|---|---|
| 0x01 | Request（C→S） | `{"op":"ping"}` 或 `{"op":"neighborhood","seed":"IRI","depth?":≤3,"limit?":≤10000}` |
| 0x02 | Response（S→C） | ping → `{pong:true, serverTimeMs}`；neighborhood → `{nodes,edges,truncated}`（Term = N-Triples 词法，与 HTTP context 端点同源） |
| 0x03 | Error（S→C） | `{code, message}`——**payload 级错误（超界/坏 JSON/未知 op）不 close 可续**；帧级错误（坏 magic/截断/非法 type/文本帧）→ Error + close(1003) |
| 0x04 | Notification | 预留 |

neighborhood 在 `default_graph()` **最新视图**上 BFS（无会话语义——不绑快照；
BFS 本体与 HTTP context 端点同一单源函数）。实测（本机 loopback warm 连接）
单跳邻域 send→recv p50 ≈ **0.1ms 量级**。

```text
C→S  524E 01 0000000000000001 00000022 {"op":"neighborhood","seed":"urn:t:a","depth":1}
S→C  524E 02 0000000000000001 000000xx {"nodes":["<urn:t:a>","<urn:t:b>"],
                                        "edges":[["<urn:t:a>","<urn:t:p>","<urn:t:b>"]],
                                        "truncated":false}
```

---

## 6D. Kafka 流式摄入

`--stream-kafka <name>=<brokers>/<topic>[?from=&format=&batch=&partition=]`（`rena serve` 参数，可重复；需启用 `kafka` feature，仓内 Dockerfile 默认编入）。每流名一个摄入任务：

- **消费**：Kafka topic（当前单分区 `?partition=N`，缺省 `0`）→ 解析（`?format=` 支持 `ntriples|nt|turtle`，缺省 `ntriples`）→ **单事务**（合法 quad + 游标推进 + 推理物化 hook〔`--reasoning` 开启时同 update 写路径单源〕）→ commit。
- **崩溃恢复**：游标进控制图 `urn:rena:sys:stream:{name}`（数据/游标同事务 `exactly-once`）——重启读 `offset+1` 续传不重不漏；`?from=` 支持 `earliest|latest`，缺省 `earliest`。
- **死信**：毒消息（解析失败）不阻断流——落死信图 `urn:rena:sys:stream:{name}:deadletter`（offset/源 cursor/错误/原文截断 512B，GSP 可读审计）。
- **绑定边界**：流绑定主 dataset（多库形态启动 fail-fast）。
- **指标**：`rena_stream_records_total{name}` / `rena_stream_deadletter_total{name}` / `rena_stream_batch_commit_ms{name}` 直方图 / `rena_stream_offset{name,cursor}` gauge（`/$/metrics` 采集；计数器随重启清零，offset gauge 跨重启持续）。
- **不支持范围**：消费者组/offset 托管、schema registry、跨分区序、SASL/TLS、tombstone 删除流。

## 6E. 版本钉扎 / 本体版本注册 / 在线迁移

**钉扎读面**（`disk` 引擎原生支持；内存后端返回 `400`）：

| 方法 | 端点 | 说明 | ACL |
|---|---|---|---|
| GET | `/dataset/{ds}/version` | `{committedVersion, pinnedCount}` | Read |
| POST | `/dataset/{ds}/pins` | 钉扎当前快照 → 201 `{ticketId, version, pinnedAtMs}`（上限 128 fail-closed） | Read |
| GET | `/dataset/{ds}/pins` | 枚举在钉票证 | Read |
| DELETE | `/dataset/{ds}/pins/{id}` | 释放 → 204（未知 404） | Read |
| POST/GET | `/dataset/{ds}/sparql?version=<ticketId>` | 钉扎读（MVCC 冻结快照）；写带 version → 400；已释放票 → 410（指引 PITR `--txid` 时点恢复） | Read |

**本体版本注册表**（命名图 `urn:rena:sys:ontology:{ds}`）：

| 方法 | 端点 | 说明 |
|---|---|---|
| POST | `/dataset/{ds}/ontology/versions?graph=<IRI>&versionInfo=<v>&makeCurrent=<bool>[&priorVersion=<v>][&backwardCompatibleWith=<v>]` | Turtle body 装载本体图 + registry 单事务登记（同 graph 重注册 = upsert）；`makeCurrent=true` 时当前版本原子翻转 |
| GET | `/dataset/{ds}/ontology/versions` | `{versions:[{graph,versionInfo,priorVersion,backwardCompatibleWith,status,loadedAt}], current}` |

**在线迁移执行器**（影子物化 + 净编辑集 + 单事务终写）：

`POST /dataset/{ds}/migration`（Admin 档；body JSON ≤8MB）：

```json
{ "script": "<SPARQL UPDATE——仅 INSERT DATA/DELETE DATA/DELETE WHERE/DELETE+INSERT…WHERE 四型>",
  "shapesGraph?": "<IRI——SHACL 门：影子态校验不过 → 422 零写>",
  "makeCurrent?": "<本体图 IRI——迁移成功后 current 原子翻转>",
  "dryRun?": false, "note?": "…" }
```

- **原子性**：影子库（committed 快照拷贝）内逐 op 顺序物化 → 净编辑集 → 单事务终写（数据 + registry 翻转 + 审计 `MigrationRecord`）；任一步失败均无残留。
- **护栏**：`ops ≤ 1024` / 影子 `≤ 2M` quads（超界 422）。
- **审计**：`urn:rena:sys:audit` 图记录 `MigrationRecord`（`scriptHash`/`outcome`/`fromVersion→toVersion`/`at`）——`dryRun` 不留审计。
- **dryRun**：影子态试算报告（净增/净删条数 + SHACL 门结果），零副作用。

**会话跨重启 resume**：`POST /dataset/{ds}/agent/sessions/{sid}/resume`——进程重启后重钉当前快照并报告 `{recorded, current}` drift（`committed_version` 为进程内提交计数）。

## 6F. Action 行为层、scenario 假设分析与联邦查询

**Action 端点族扩充**（`/dataset/{ds}/action` 既有族之上）：

| 方法 | 端点 | 说明 | ACL |
|---|---|---|---|
| POST | `/dataset/{ds}/action/revert?exec=<执行IRI>` | 撤销——审计自足逆编辑集 + 链一致性校验（被后续写覆盖 = 409 冲突清单）+ revert 自身入审计（`rena:reverts` 链）；版本验证 + 持门重物化并发模式 | Write |
| POST | `/dataset/{ds}/action/batch` | 批量提交——body JSON 数组 `[{"actionType":"<名或IRI>","params":{...}}]`，逐 action 单事务（原子粒度 = 单 action），`failFast` 缺省 false；响应 `{"receipts":[...]}` | Write |

**webhook 副作用通知**：ActionType 声明 `rena:webhook <url>` → commit 成功后异步 POST 回执 `{"execId","status","editsApplied"}` 到声明 url（投递失败绝不回滚已提交事务；投递结果回写审计图 `<<exec rena:webhook url>> rena:webhookStatus "ok"|"error:…"`）。出站白名单 `--action-webhook-allowed-host`（缺省 loopback-only；SSRF fail-closed）；超时 5s + 1 次重试。

**`ActionType` `rena:simulationFacet` 单源双路（`v0.10.4`；`v0.10.5` `#140` 补齐 `rena:paramIsActor`）**：`--actions-file` 中的 `rena:ActionType` 可附加 `rena:simulationFacet`（声明 `rena:simActionId`、`rena:simParam`/`domainMin`/`domainMax`/`domainStep`/`domainValues`/`rena:paramIsActor`、`rena:precondition`、`rena:simEffect`、`rena:order` 与 `rena:visibility`/`witness`），加载期与 `rena:parameterShape` 执行参数闭合校验，使同一动作契约可同时服务于事务性 `/action` 与 ON-HDS 因果推演；仅含 `simulationFacet` 而不声明 `updateTemplate` / `functionRule` 时，`/action` 显式拒绝零写入。`v0.10.5` `#140` 起，在 `POST .../branches/{branch}/plan`（`BeamHybridPlanner`）规划搜索前，`ActorDiscoveryContext` 按四级顺序推导主体（`ActionParamSpec.is_actor` / `rena:paramIsActor` → `Actor` 及 `rdfs:subClassOf*` / `cog:holder` → 首非原始类型实体参数 → `explicit_actors`）；当 `action_schemas` 非空但在当前世界视图中匹配 `0` 个可发现主体实体时，搜索前 Fail-Closed 返回 HTTP `400`（`INVALID_SCHEMA: NoDiscoverableActor: ...`）。

**`scenario` CoW 假设分析（已标废弃）**：`POST /dataset/{ds}/scenario?name=<iri>` 创建时钉扎分叉点快照（记录 fork txid），假设写入既有命名图，`GET /ec/intervals?scenario=<iri>` 读取 `E = (B - D) ∪ A` 叠加视图，`POST /dataset/{ds}/scenario/merge`（body `{"name":"<iri>"}`）执行三方合并（冲突返回 409 冲突清单）。内存后端返回 501。**自 `v0.10.4` 起 `/dataset/{ds}/scenario*` 响应携带 `Deprecation: true`、`Link: </v1/api/causal/v1/datasets/{ds}/branches>; rel="successor-version"` 与 `X-Rena-Deprecated` 响应头**，推荐迁移至 `causal/v1/branches`。

**联邦 SERVICE**：`SERVICE <endpoint>` 子句支持远端 SPARQL 1.1/1.2 执行（`VALUES` 自动下推 `≤256` 行 / `1024` 值；并支持解析远端 `application/sparql-results+json` 返回的 `triple` 项与 `its:dir` 书写方向字面量），`SERVICE SILENT` 在远端失败时返回空解，非 SILENT 返回查询错误。出站白名单通过 `--service-allowed-host` 配置（缺省 loopback-only），超时 10s、结果行上限 100k。支持 `SERVICE ?ep` 变量端点。

**扩展格式装载**（GSP/`LOAD` 同面）：支持 HDT v1（`application/hdt`/`.hdt`）、OBO 1.4 flat（`text/obo`/`.obo`）、GraphML（`application/graphml+xml`/`.graphml`）、GEXF（`application/gexf+xml`/`.gexf`）、OWL/XML（`application/owl+xml`）与 Manchester Syntax（`text/manchester`）。

**OWL EL/QL profile**（`--reasoning owl-el|owl-ql`）：`owl-el` 采用补全规则表前向物化；`owl-ql` 采用 `PerfectRef` BGP 段查询重写（不物化）。

**多模态 KG 三层**：引用层 `mm:` 词汇（`mm:MediaObject`/`mediaUrl`/`mediaType`/`fieldOf`）与 `crates/rena-shacl/shapes/media.ttl`；embedding 层支持 `--vector-field IRI:DIM` 多字段独立 HNSW 索引与 sidecar 持久化；对齐层 `mm:alignedTo` + reifier 注解 `mm:alignmentConfidence`（图 `urn:rena:mm:alignment`）。

---

## 7. 错误码速查

| HTTP | 场景 |
|---|---|
| 400 | SPARQL 语法错 / 不支持特性 / 非法 `; version=` 参数或 `1.2-basic` 遇 triple term / 冲突选图或 `using-graph-uri` 参数 / 资源护栏超限 / 参数校验失败 / `NoDiscoverableActor`（#140 无可用动作主体，含 `INVALID_SCHEMA` 前缀） |
| 401 | Basic 认证失败（启用 auth 时） |
| 403 | ACL 未匹配 / LOAD 越白名单 |
| 404 | dataset 不存在 / **GSP 不存在具名图（`GET`/`HEAD`/`DELETE ?graph=`）** / 规则集不存在 |
| 406 | Accept 存在但无可接受响应类型（含显式 `q=0`、不兼容 `; version=1.1\|1.2-basic` 降级、或 JSON-LD 请求遇 triple term） |
| 409 | 因果分支 `head_digest` / 提案审批 `cas_lock` 冲突 / scenario 合并冲突 / promote 审批冲突 / `X-Rena-Expected-Version` 乐观锁冲突 / 规则集重名 |
| 410 | pin 票已释放或过期 / **`/ui/assets/world/*` 旧交互页面已退役（`410 Gone`）** |
| 413 | body 超限（`--max-causal-payload-bytes` 因果载荷默认 2 MiB；query/update/GSP/rulesets 2MB；SHACL shapes 8MB；bulk-insert 32MB） |
| 415 | Content-Type 不支持（GSP/SHACL/SRL 规则集入口分派之外） |
| 422 | `FocusBudgetHook` 焦点检索/推演预算违例 / SHACL 校验或提交前门禁违例（附报告体）/ 规则集不可分层 `stratification_error` / `export` RDF 1.1 遇 1.2 词项 |
| 429 | **因果分支/提案配额超限（默认每库 64 分支 / 每分支 256 活跃提案）** / 限流 / `--max-datasets` 配额超限（附 Retry-After） |
| 500 | 内部错误（响应体含 `traceId=`，可沿日志定位） |

---

## 8. 客户端迁移备忘（自 Fuseki / 早期版本）

1. baseURL 用含路径段前缀（rena 侧 `http://host:3030/dataset`）——脚本体零改动；
2. GSP POST/PUT 成功码：201（新建）| 200（已存在/默认图），勿以 204 硬断言；`PUT` 已为单事务原子替换，**`GET`/`HEAD`/`DELETE ?graph=<缺失>` 返回 `404`**；
3. 无参 `GET /sparql` / `/query` 返回 Service Description（`200`），探活请用 `GET /$/ping`（或 `/dataset/$/ping`）；
4. `text/csv` 出口遵循 W3C 裸输出（不含 `<...>` / `@lang` / `^^<dt>`），需词法后缀请用 TSV/JSON/SRX；
5. SPARQL 1.2 RL 规则文本使用 `NOT GROUND` / `WHERE GROUND` 与 `GROUP`，`ProofPath` 读取 `negativeGuards[].groundOnly`；
6. 动态建库 `dbType` 传 `rena-mem`/`rena-disk`；
7. 远程 http(s) LOAD 暂不支持，先落本地 `--load-root` 白名单目录；
8. 详细偏差清单（含 `unionDefaultGraph` 口径等）见接口文档 SSOT §1.5。


## 9. `/$/ui/context` 与原 PySD 系统动力学运维接口退役说明

`GET /$/ui/context` 提供当前认证身份、可读数据集及各库的 `canWrite`/`canAdmin`（响应不缓存），服务 `/ui` 控制台（`v0.10.4` 新增 `#panel=workbench` 面板；可通过 `--ui-public-origin` 配置反向代理受信 Origin）。

> **v0.10.4 架构退役公告（`WP-P3-3`）**：原 PySD 外置计算执行器及 `/dataset/{ds}/sd/*` 系列接口已从代码库彻底移除：
> - 所有 **`/dataset/{ds}/sd/*` 路由统一返回 `404 Not Found`**；
> - 原 **`/ui/assets/world/*` 静态演示视图统一返回 `410 Gone`**；
> - **`/dataset/{ds}/scenario*` 已标废弃**（响应携带 `Deprecation: true`、`Link: </v1/api/causal/v1/datasets/{ds}/branches>; rel="successor-version"` 与 `X-Rena-Deprecated` 响应头，不含 `Sunset` 头）；
> - 所有系统动力学仿真、反事实演进与剧情因果工作台已统一收敛至 `§0A` 中的 **`causal/v1/branches`**（ON-HDS v2 RK4/RK45）、统一 **`/mcp`** 与 `/ui#panel=workbench`；传统 `.stmx`/`.xmile` 格式互通由纯 Python 标准库离线工具 `tools/rena-sd`（`validate` / `export`）承接，详见 [ON-HDS 动力学与 XMILE 桥接教程](howto/system-dynamics.md)。

## 10. 物理 dataset 导出与协议选图

`GET /dataset/{ds}/export` 使用该 dataset 的 **Read** 权限，成功返回 `200 application/json`。导出同一不可变视图中的物理 default 与全部 named 图（含空图及 ontology），不消费 `unionDefaultGraph` 投影。`namedGraphs` 列出全部命名图 IRI（含空图）。

| JSON 字段 | 契约 |
|---|---|
| `profile` | 默认 `rena-physical-dataset/1`；传 `?profile=rena-physical-dataset/2` 启用 RDF 1.2 无损导出 |
| `complete` | 仅全量目录与正文成功完成后为 `true`；失败无部分成功 envelope |
| `physicalDefault` | 固定 `true`，正文 default 图是物理 default |
| `snapshotVersion` | 当前不可变视图的持久 txid；不是 pin ticket |
| `storageFormat` | 存储视图报告的格式代次（disk `fmt v8`）；不作为历史完整性的独立证明 |
| `namedGraphs` | 全部 named graph IRI 数组，包含空图 |
| `quadCount` | 正文物理 quad 数；同 SPO 跨 graph 分别计数 |
| `nquads` | `rena-physical-dataset/1` 为 RDF 1.1 N-Quads（遇 1.2 词项返 `422`）；`rena-physical-dataset/2` 为 `NQuadsStarSerializer` 无损 RDF 1.2 N-Quads；整个 dataset 共用一次 blank scope |

| 参数 | 默认上限 | 约束 |
|---|---:|---|
| `maxQuads` | 100000 | 正十进制整数且不超过有效服务器上限 |
| `maxGraphs` | 10000 | 同上 |
| `maxBytes` | 33554432 | 包含 JSON 转义后 envelope、目录与正文 |
| `maxMs` | 30000 | 收集与序列化墙钟预算 |
| `version` | 无（当前快照） | 既有 pinned **ticket ID**（`POST /dataset/{ds}/pins` 返回的 `ticketId`） |

错误状态码：`400` 非法参数/预算；`401`/`403` 认证权限不足；`404` 库不存在；`406` 无可接受 JSON；`408` 超时/取消；`410` pin 已释放；`413` 字节/图/quad 超预算；`422` RDF 1.1 不支持词项或 blank token 冲突；`501` 后端/迁移库 `inventoryComplete=false` 无法给出完整目录；`500` 内部错误。

**协议选图**：GET URL、raw `application/sparql-query` POST URL 与 `application/x-www-form-urlencoded` POST 保留重复 `default-graph-uri` 与 `named-graph-uri` 全部值，在 AST 上完整覆盖 `FROM`/`FROM NAMED`（可与 `version=<ticketId>` 组合）；渠道冲突或非法绝对 IRI 返回 `400`。

**`fmt v8` 图目录与 GSP 语义**：`CREATE` 建立空图身份，`DELETE` 最后 quad 与 `CLEAR` 保留空图目录，`DROP` 移除目录。Named GSP `PUT` 通过 `execute_update_atomic` 在**单事务**内原子执行 `CREATE SILENT → CLEAR SILENT → INSERT DATA`（任一步失败整请求回滚零残留）；`POST` 按实际图身份返回 `201`（新建）/ `200`（已存在）/ `204`（raw 空 body 无注释）；`GET`/`HEAD`/`DELETE` 对不存在具名图返回 **`404`**；Named `DELETE` 对已存在图执行 `DROP SILENT` 返 `204`。从 `v4`/`v5` 迁移的目录 `inventoryComplete=false`（`export` 501），而 `v6`/`v7` → `v8` 迁移及新建 `fmt v8` 库支持完整导出；旧格式原目录保持只读、不混跑跨版本 Raft 节点。详细实操见 [CLI 参考](cli-reference.md) 与 [物理 dataset 传输与迁移](howto/physical-dataset-transport.md)。
