# rena 用户文档（v0.12.0）

> **rena** —— 原生图谱数据库与通用世界因果决策平台：Rust 原生统一服务端 **`rena`**，兼具 SPARQL 1.1 / 1.2、SHACL 1.1 / 1.2、RDF 1.2 与 OWL 推理内核，集成 **ON-HDS 混合动力因果引擎**、**自研 GVR + Streamable HTTP MCP 统一网关** 与 **可插拔 Apache Jena / Fuseki 协议兼容层**。

### 快速启动

```bash
# 方式 A：从源码构建启动（推荐）
cargo build --release -p rena
./target/release/rena serve --storage disk --dir ./rena-data --port 3080
curl -s http://127.0.0.1:3080/v1/plugins

# 方式 B：使用仓内 Dockerfile 本地构建容器镜像或直接拉取发布镜像启动（Debian 13.8 运行时）
docker build -f infra/docker/Dockerfile -t quay.io/xingdongweitu/rena:0.12.0 .
docker run -d --name rena -p 3080:3045 -v rena-data:/data quay.io/xingdongweitu/rena:0.12.0
# 浏览器打开 http://localhost:3080/ui
```

---

## v0.12.0 平台核心能力

> **0.12.0 Living Ontology L2 统一演化内核与亿级性能冲刺（`ADR-017` · `#207`）**：
> - **Living Ontology L2 与 `D2-B` 净身（`#215`–`#220`、`#225`）**：新增 `rena-lo-evolve` / `rena-lo-ledger`（连同 `rena-lo-spi` / `rena-lo-ops` / `rena-lo-engine` / `rena-lo-verify` / `rena-plugin-lo`，全仓 **34** 个 workspace crate）；统一 `lo/v1` 与 `rena-world-*` 双轨栈并交付 `/solvers`、`/evolve`、Mandatory Marking / RLS 强制视图隔离（`/admin/markings`、`--auth-markings`、Oracle-Free `404`）、最小瓶颈割集与核外探索器窄协议（`/bottleneck`、`/explorer:simulate`、`rena-explorer/1`）、持久稀疏账本与非回溯 `SchemaEpoch N+1` 演进（`/ledger*`、`/proposals/epoch*`）。按 `D2-B` 完成 `rmeta.ttl` v2 一步净身（`43 -> 36` 纯元词项 + `4` 元形状，`dormancyWindow -> stalenessWindow`）、物理移除 `POST /lo/retcon` 与 `lo_retcon`（返 `404`，改为 `/lo/commit` `reclassify_assertions_to_belief` 或标准 SPARQL 1.2 Reifier），`/mcp` 收敛为 **14 枚 `lo_*` 活态本体工具**，`causal/v1` 标注 `Deprecation: true` / `Sunset: v0.13.0`。
> - **亿级 `bulk-load v8` 冲刺与冷缓存调优（`#224`、`#226`、`#227`、`#228`）**：修复跨挂载 `EXDEV` 与 `ColdBlockCache` `128 MiB` 悬崖（升级 2-bit 优先级 CLOCK + `TwoHit <= 4096`），`52c2c1df` 同机 100M `aarch64` 实测 WatDiv **`95.68s` / `1,148k t/s` / `2,356 MiB` / `WD_C2 27.73ms`**、BSBM **`152.72s` / `655k t/s` / `6,922 MiB` / `BI1 2.25ms`**，固化三层版本出口性能门禁（Tier A 1M / Tier B 100M / Tier C LO L2 10k）。
> - **`fmt v8` 分层存储、向量化执行与基础能力（继承 `v0.11.0`）**：`fmt v8`（兼容 `v4`/`v5`/`v6`/`v7` → `v8` 只读迁移）、64-bit 保序内联 `TermId`、延迟解码与槽位化、统一 CBO 与块级跳跃聚合/半连接早去重、1024 行列块 SIMD + Morsel、WAL 组提交、`RCIC/RDIC/RDS/RTT/RRX/CDLT` 盘外冷热分层与并发块缓存、`--memory-budget-mb` 统一预算控制器以及 Linux `tikv-jemallocator` / Windows `mimalloc`。
> - **核心读写倍增与主体发现（承接 `0.10.5` / `0.10.6`）**：`#138`/`#139`/`#143` 并发与规划器优化、`#137` HNSW 覆写零脏读、`#140` 静态主体推导 Fail-Closed。
>
> **0.10.4 既定收口特性（继承沿用）**：
> - **因果与 MCP 能力收口**：`causal/v1/branches` 扩展至 **27 个 HTTP 操作**（新增提案 8 态审批流 `proposals.submit/decide/query`、`revert`、`merge`、三视角 `view`、每库/分支配额与 GC 等）；统一 `/mcp` 收口为 **7 枚黄金原语**（`world_dataset` + `world_context` / `world_stage` / `world_rehearse` / `world_commit` / `world_plan` / `world_timeline`）及按需经 `OagToolsPlugin`（`rena.oag.tools`）按原始 `oag:name` 桥接的 OAG 工具（禁止占用 `world_*`，默认 `Author` 档、`oag:perspectiveSafe true` 可放行至 `Agent` 档），并引入 `DEC-016`（`--auth-principal`、`X-Rena-MCP-Profile`、`X-Rena-On-Behalf-Of`）三层权限裁剪。
> - **OpenAPI 3.1.0、ON-HDS v2 与 Web 工作台**：统一网关新增 `GET /v1/openapi.json`；PySD 外置执行器与 `/dataset/{ds}/sd/*`（`404`）、`/ui/assets/world/*`（`410 Gone`）已正式退役，由原生 **ON-HDS v2**（RK4/RK45 + `ActionType` `rena:simulationFacet`）与离线 `tools/rena-sd`（XMILE 1.0 验证/导出）承接；`/ui` 升级为 8 面板控制台（新增 `#panel=workbench`）；Fuseki `/dataset/{ds}/mcp` 与 `/dataset/{ds}/scenario*` 返回标准 `Deprecation: true`、`Link: ...; rel="successor-version"` 与 `X-Rena-Deprecated` 迁移响应头。
> - **CLI 与迁移修复（`#87`）**：新增 `rena init` 子命令与 4/5 段 `--auth-file` 主体格式；移除 `--sd-worker-*`；修复 `v4` 只读迁移在缺失 0 字节伴生文件时的 `NotFound` 报错及错误遮蔽问题。

- **统一服务端二进制 `rena`**：单个服务端可执行文件集成 `serve` / `load` / `bulk-load` / `migrate` / `restore` / `init` / `help` 七个子命令，无 JVM、无外部运行时依赖；支持 `--compat-fuseki=false` 关闭 Fuseki 兼容端点，以纯 `/v1/*` + `/mcp` 模式运行。
- **自研统一网关 `rena-apiserver`（`rena-api/1`）**：提供 `/v1/health`、`/v1/plugins`、`/v1/api`、`/v1/api/{group}/{version}` 发现面、**`GET /v1/openapi.json`**（OpenAPI 3.1.0）、原生 **`/v1/datasets` 全生命周期控制面**（CRUD + `compact` + `backup`）、按 `Tenant -> Dataset -> Branch` 收口的单 `v1` 快捷入口 `/v1/datasets/{dataset}/{group}/*` 与显式 GVR 路由（显式未注册库或 `default` 已删时 Fail-Closed `404`），以及基于 `rmcp 3.12.0` 的进程级 Streamable HTTP `POST|GET|DELETE /mcp`（**7 枚 `world_*` 黄金原语** + **14 枚 `lo_*` 活态本体工具**〔默认挂载 `rena.lo`〕；装配 `--oag-tools-file` 时自动挂载 `OagToolsPlugin` 并按原始 `oag:name` 暴露工具，受 `DEC-016` / `H-5` 三层权限收敛约束）。
- **轻量插件标准 `rena-plugin/1`**：通过 `Capability`、`Extension`、`Compat` 三类插件描述符统一注册生命周期、鉴权分级与 HTTP/MCP 同源操作；支持 `--disable-plugin <ID>` 按插件 ID 精细停用。
- **ON-HDS v2 世界因果引擎与 `rena-plugin-causal`**：内置 **`rena.causal.branches`** 扩展插件（`causal/v1/branches`，直挂平台共享 `DatasetRegistry`），提供 **27 个 HTTP 操作**（初始化、列表/查询/删除、零拷贝 CoW `(Adds, Deletes)` `fork` 与 W3C `PROV-O` 血缘、分支叠加态 SPARQL、角色四值认知非干涉投影与动作查询、`rehearse`、`step`、`plan`、`audit`、`mutate`、`patch validate/promote`、`revert`、`merge`、8 态提案流 `proposals.submit/decide/query`、三视角 `view`、配额 `quota.get/set` 与 `gc_all/gc_branch`），默认配额每库 64 分支 / 每分支 256 活跃提案 / 2 MiB 载荷；支持 `rena-narrative-world/1` 声明式世界编译、`ActionType` `rena:simulationFacet` 与推演，并在 `/ui` 提供 `#panel=workbench` 交互工作台。

---

## 为什么选 rena

- **标准兼容第一梯队（W3C `2026-11-28` 钉版基线 · `v0.10.4` 实测复核）**：全工作区 `361` 个测试套 `2,310 passed / 0 failed`（`33 ignored`）且 `--release --ignored` 门禁 `361` 套 `24 passed / 0 failed`：**RDF 1.2 `351/351` + `rdf-semantics 29/29`**、**SPARQL 1.2 `251/251`**、**SHACL 1.2 `605/605`**（SHACL 1.1 `120/120`）、**SPARQL 1.2 RL `367/367`**（四套 1.2 均为 100% / 零豁免），采用单一 1.2 内核 + `; version=1.1|1.2|1.2-basic` 门控长期兼容 1.1 客户端，并支持任意标准 SPARQL 客户端经 `rena.compat.fuseki` 直连。
- **本体与因果动力合一（ON-HDS）**：不再局限于静态图查询或孤立 ODE 数值框，在同一底座内完成 RDF 图拓扑升维、Belnap 四值认知非干涉投影与有界博弈/分岔规划。
- **性能对标工业级图数据库**（vs Neo4j 5.26，百万级实测）：点查反超 4.9×、两跳遍历反超 1.4×、并发三档全反超（饱和 836 rps 零错误）；vs Apache Fuseki：装载快 3.2×、查询形态全面持平或更快（百万级实测基准）。
- **生产级可靠性**：写原子性对齐 Jena 事务串行化；查询三重护栏（墙钟 / 行配额 / 内存配额）；WAL 崩溃恢复（百万级重启 ~4s）；`fmt v8` 冷热分层存储与物理快照完整导出（`rena-physical-dataset/1` 与 `/2`）；磁盘紧凑度 ~20× 于同类。
- **Rust 单二进制 + 插件化**：统一 `/v1/*` + `/mcp` + 可卸载 Fuseki 兼容层；进程内嵌形态（`rena-wasm` SDK）同源核心。

> **0.10.1 W3C 2026-11 对齐升级与客户端适配提示（面向早期消费方）**
> 1. **GSP 缺失具名图返回 `404`**：`GET`/`HEAD`/`DELETE /dataset/{ds}/data?graph=<uri>` 对不存在的具名图返回 `404`（不再返回 `200 空体` 或 `204`）；`PUT` 升级为单事务原子替换。
> 2. **无参 `GET /sparql|query` 返回 Service Description**：完全不带 `query` 参数的 `GET` 返回 `200` Service Description（不再返 `400`），且 `/sparql`、`/query`、`/update` 均附带 `Link: rel="service-desc"`；健康探活请改用 `GET /$/ping`。
> 3. **CSV 输出遵循 W3C 裸串规范**：`text/csv` 不再附带 IRI 尖括号 `<...>` 或字面量 `@lang`/`^^<dt>`；需要类型与语言标签请使用 `text/tab-separated-values`、JSON 或 SRX（`its:version="2.0"`）。
> 4. **SPARQL 1.2 RL 关键字与字段更新**：`NOT DATA`/`WHERE DATA` 更名为 `NOT GROUND`/`WHERE GROUND`，支持 `GROUP` 聚合与 `application/sparql-rl`；`ProofPath` 中 `negativeGuards[].dataOnly` 更名为 `groundOnly`。详情见 [HTTP API 与 MCP 参考](./api-reference.md)。
>
> **0.10.3 缺陷修复提示（`#107`，兼容 `0.10.1`/`0.10.2` 平滑升级）**：
> - **导出空白节点直接 `INSERT DATA` 往返**：SPARQL Update/GSP 写路径迁出 `_:__*` 保留前缀且 SPARQL 词法对齐 W3C `BLANK_NODE_LABEL`（支持 `-` 与非末尾 `.`）；`GET /export` 与 GSP `GET` 自动对历史已落盘 `_:__*` 执行无冲突重映射 `exp_bn_{n}`，导出 N-Quads 可直接 `POST /update` 导入，无需客户端再替换 `_:` 标签。
> - **SHACL §6.2.1 无 `/`/`#` 的 URN 参数名解析**：`sh:SPARQLRuleTemplate` 与自定义 `sh:ConstraintComponent` 参数支持 `<urn:x:targetProp>` 等多段 URN 本地名提取；仅含单冒号的 `<urn:targetProp>` 或非法 SPARQL 变量名按规范 fail-closed 返回 HTTP `400`。

---

## 按你的角色进入

**🔗 集成者（把 rena 接进你的应用 / Agent / 叙事系统）**
[ON-HDS 世界因果引擎指南](./world-causal-engine.md) · [插件开发与接入（rena-plugin/1）](./howto/plugin-development.md) · [统一 API & MCP 参考](./api-reference) · [MCP 接入](./howto/mcp-integration) · [Agent 记忆与会话](./howto/agent-memory) · [WebSocket streaming](./howto/websocket-streaming) · [Kafka 流式摄入](./howto/kafka-streaming) · [GraphRAG 检索模式](./howto/graphrag-pattern) · [嵌入式 SDK](./howto/embedded-sdk)

**🛡 运维（部署与守护实例）**
[部署指南](./deployment) · [配置参考](./configuration) · [CLI 参考](./cli-reference) · [运维手册](./operations) · 集群高可用（Enterprise） · [备份与 PITR](./howto/backup-pitr) · [多租户安全](./howto/security-multitenant) · [物理 dataset 传输与迁移](./howto/physical-dataset-transport.md)

**👨‍💻 应用开发者（建模、规则与推演）**
[Quick Start](./quickstart) · [SHACL 校验与规则](./howto/shacl-validation) · [Event Calculus](./howto/event-calculus) · [scenario 假设分析](./howto/scenario-whatif) · [在线本体迁移](./howto/ontology-migration) · [neurosym 打分](./howto/neurosym-scoring) · [OAG 工具与动作](./howto/oag-tools-action) · [系统因果预测工作台](./howto/system-dynamics)

---

## 全部任务教程（20 篇场景教程 + ON-HDS 专题）

| 教程 | 你将达成 |
|---|---|
| [ON-HDS 世界因果引擎指南](./world-causal-engine.md) | `causal/v1/branches` 27 HTTP 操作 + `/v1/datasets`、6 枚世界原语、CoW 分叉与 W3C `PROV-O` 血缘、8 态提案、三视角与 `#panel=workbench` |
| [插件开发与接入（`rena-plugin/1`）](./howto/plugin-development.md) | 编写 `Capability`/`Extension`/`Compat` 插件、统一 `/mcp` 7 原语与 `OagToolsPlugin` 桥接、`--compat-fuseki`/`--disable-plugin` 控制 |
| [MCP 接入](./howto/mcp-integration) | 统一进程级 `/mcp`（7 枚黄金原语 + OAG 工具 + `DEC-016`）；兼容入口 `/dataset/{ds}/mcp` 已标废弃（含 `Deprecation`/`Link` 头） |
| [Agent 记忆与会话](./howto/agent-memory) | 四原语记忆 + MVCC 快照 + draft→promote 审批 |
| [WebSocket streaming](./howto/websocket-streaming) | 二进制帧流实时取图邻域 |
| [Kafka 流式摄入](./howto/kafka-streaming) | 数据流 `exactly-once` 入图 + 死信 + 断点续传 |
| [GraphRAG 检索模式](./howto/graphrag-pattern) | `ppr` + kNN + `bestCandidate` 拼装检索-扩展-重排-演进 |
| 集群高可用（Enterprise） | 分布式 Multi-Raft 集群高可用与故障转移（随企业版提供） |
| [备份与 PITR](./howto/backup-pitr) | 在线备份 + 时点恢复 + 集群→单机灾难恢复 |
| [在线本体迁移](./howto/ontology-migration) | 零停机本体升级 + 钉扎读 + 会话 `resume` |
| [Event Calculus](./howto/event-calculus) | 事件效应建模与 `holdsAt` 时刻查询 |
| [neurosym 打分](./howto/neurosym-scoring) | 接真实模型做候选打分排序与缓存 |
| [SHACL 校验与规则](./howto/shacl-validation) | 数据质量约束（含 `sh:condition`）+ SHACL 1.2 Inference Rules + SPARQL 1.2 RL |
| [多租户安全](./howto/security-multitenant) | auth/ACL/TLS/限流装配 |
| [OAG 工具与动作](./howto/oag-tools-action) | 三类工具注册/调用/审计 + action 管线 |
| [Action webhook/revert/批量](./howto/action-webhook-revert) | 副作用通知 + 撤销 + 批量提交 |
| [联邦查询 SERVICE](./howto/federated-service) | 跨实例/跨端点联邦（含 RDF 1.2 `triple`/`its:dir`）+ SSRF 白名单 |
| [scenario 假设分析](./howto/scenario-whatif) | 原 `/dataset/{ds}/scenario*` 已标废弃，推荐迁移至 `causal/v1/branches` CoW 分支与 `#panel=workbench` |
| [系统因果预测工作台](./howto/system-dynamics) | PySD 与 `/sd/*` 已退役（`404`/`410 Gone`），全面迁移至 ON-HDS v2 原生仿真与 `tools/rena-sd` 离线 XMILE 桥接 |
| [物理 dataset 传输与迁移](./howto/physical-dataset-transport) | 完整物理快照导出（`rena-physical-dataset/1` 与 `/2`）、pin 钉扎与 `v4/v5/v6/v7 → v8` 迁移（`0.10.4 #87` 修复缺失 0 字节文件迁移） |
| [嵌入式 SDK](./howto/embedded-sdk) | 浏览器 / Node 进程内嵌完整引擎 |

---

## 参考层

| 文档 | 内容 |
|---|---|
| [Quick Start](./quickstart) | 10 分钟：起服务、调统一 `/v1/*` 与 `/mcp`、装 RDF、跑 SPARQL |
| [部署指南](./deployment) | 多场景：本地试用 / 单机生产 / TLS+ACL / 集群 HA / 纯统一网关 / Fuseki 迁移 |
| [配置参考](./configuration) | `serve` 全部 69 项 CLI 参数（分类、默认值、联动语义与内存预算） |
| [CLI 参考](./cli-reference) | `rena` 7 个子命令清单：`serve` / `load` / `bulk-load` / `migrate` / `restore` / `init` / `help` + 环境变量 |
| [运维手册](./operations) | 监控 / 备份恢复 / 性能护栏 / 故障排查 / `fmt v8` 存储升级 |
| [HTTP API 与 MCP 参考](./api-reference) | 统一 `/v1/*` + `/mcp` 网关 & SPARQL / GSP / SHACL / Fuseki 兼容端点速查 |
| [标准符合性](./standards) | W3C 套件通过率、平台网关与 MCP 协议规范引用 |

---

## 能力一览

| 面 | 能力 |
|---|---|
| 统一 API 网关 | `rena-apiserver`（`rena-api/1`）：`/v1/health`、`/v1/plugins`、`/v1/api/{g}/{v}`、`/v1/openapi.json`、原生 `/v1/datasets` 与 `/datasets/{dataset}/...` GVR 动态路由 |
| 统一 MCP 网关 | 进程级 Streamable HTTP `/mcp`（`POST` / `GET` / `DELETE`，基于 `rmcp 3.12.0`）：**7 枚 `world_*` 黄金原语**（`world_dataset` + 6 个世界原语）+ **14 枚 `lo_*` 活态本体工具**（默认挂载 `rena.lo`）+ 动态 `OagToolsPlugin` + `DEC-016` / `H-5` 三层权限裁剪；旧 `/dataset/{ds}/mcp` 已标废弃 |
| 插件体系 | `rena-plugin/1`（`Capability` / `Extension` / `Compat`）；支持 `--compat-fuseki=false` 卸载兼容层及 `--disable-plugin <ID>` |
| 世界因果引擎 | ON-HDS v2：`causal/v1/branches` 27 HTTP 操作、零拷贝 CoW `(Adds, Deletes)` 与 W3C `PROV-O` 血缘、8 态提案、三视角、RK4/RK45 与 `rena:simulationFacet`、Belnap 四值认知与 Beam/MCTS 规划 |
| 查询语言 | SPARQL 1.1 全量 + SPARQL 1.2（triple term / reification / langDir / `SparqlVersionProfile` `; version=` / Service Description + `Link: rel="service-desc"` / `using-graph-uri` / SRX `its:version="2.0"` / CSV W3C 裸输出） |
| 校验 | SHACL 1.1 / 1.2（Core 含 `sh:condition` + NodeExpr + SPARQL + Inference Rules `sh:TripleRule`/`sh:SPARQLRuleTemplate`/`sh:baseGraph`/`sh:RuleSet`/`sh:ruleProcessor` + `q` 值协商） |
| 推理 | RDFS / OWL EL / OWL QL / OWL RL（含证明链 provenance）+ **SPARQL 1.2 RL**（原 `shacl12-rules`，`NOT GROUND`/`WHERE GROUND`/`GROUP`/`application/sparql-rl`） |
| 时态推理 | Event Calculus（事件效应 → fluent 区间物化；`rena:holdsAt` 时刻查询 / 区间端点） |
| 自演化 | 多候选不覆盖 + 置信度（`rena:bestCandidate`）+ 时态区间（`validFrom`/`validUntil`） |
| 协议 | Fuseki 兼容层（`rena.compat.fuseki`）：SPARQL Query/Update（含 `X-Rena-Transaction: atomic`）/ GSP（含 `HEAD` / 缺失具名图 `404` / 单事务原子 `PUT`）/ RDF 1.2 六格式（含 `; version=` 协商）/ Service Description / CORS |
| 图管理 | 多库动态建删 / named graphs / unionDefaultGraph / `rena-physical-dataset/1` 与 `/2`（RDF 1.2）导出 |
| 安全 | Basic auth（argon2id）/ per-dataset ACL / TLS / 限流 |
| 向量 | HNSW 近似 kNN + 精确 kNN（`rena:knn` / `rena:knn_ann`） |
| 嵌入式 | wasm SDK（Store 句柄复用形态，~2–4MB；点查/宾语绑定查询毫秒级） |
| 运维 | Prometheus 指标 / 结构化日志 / `/ui` Web 控制台 |

---

## 支持与反馈

- 版本记录与演进历史：见发布仓库根级 `CHANGELOG.md` 与 Releases
- 商业支持与合作：项目维护方

---
*本文档面向 rena 使用者；研发侧文档（架构 / 规则 / 台账）见站点导航「设计」「规则」段。*
