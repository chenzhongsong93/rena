# Rena 插件架构与注册协议标准（`rena-plugin/1`）

> **文档权威定位**：本文档是 **Living Ontology（活态本体）**平台（内核代号 **ON-HDS**）全平台**统一二进制（`rena`）+ 统一网关（`rena-apiserver`）+ `Build-In` / `Build-With` 可插拔能力体系**的架构与插件注册协议唯一权威标准（SSOT，对应 `ADR-015`）。所有内核原生能力（`Build-In`）、动态 HTTP/MCP 领域扩展插件（`Build-With`）与兼容适配层插件，均须遵守本协议（顶层口径见 [概念对齐](../00-charter/概念.md) 与 [护栏](../00-charter/护栏.md)，引擎 SPI 见 [ON-HDS 核心架构](rena-world-engine.md)）。
>
> **状态说明**：本标准协议与纯轻量化 SPI（`crates/rena-plugin-spi`）、以及 ON-HDS 7 个既有 L5b 能力插件向 `RenaPlugin` 的合规接入已在 **0.10.0（Issue #79）** 落地；自研统一网关 `crates/rena-apiserver`、`rena-fuseki` 兼容挂载控制（`--compat-fuseki` / `--disable-plugin`）已在 **Issue #80** 落地；通用叙事编译器（**Issue #81**）与四大文字叙事实战（**Issue #82**）已闭环；**Living Ontology 前置切片 `WP-P0-0b`（Issue `#109`）**已完成 `DEC-021` 三层隔离树 **`Tenant -> Dataset -> Branch`** 收口，落地平台原生 `/v1/datasets`（`DatasetAdminPort` + 共享 `DatasetRegistry`）、`/datasets/{dataset}` GVR Fail-Closed 路由、`crates/rena-plugin-causal`（`rena.causal.branches` / `causal/v1/branches` 15 操作）及 CoW `(Adds, Deletes)` + W3C `PROV-O` 基础血缘（契约详参 [自研统一 API 与 MCP 网关标准](api/rena-api-standard.md)）。

---

## 一、核心设计原则

1. **单一二进制运行形态（Unified Binary）**：全仓对外永远只交付唯一可执行文件 **`rena`**（`crates/rena`，正式二进制 `rena` / `rena.exe`，容器内路径 `/usr/local/bin/rena`），类似 Kubernetes 控制面统一装配入口；禁止为每条产品线或业务线另起孤立 HTTP/MCP 二进制造成端口、鉴权、配置与运维碎片化。
2. **统一网关与插件注册解耦**：网关层（`rena-apiserver`）仅依赖纯轻量 SPI crate **`rena-plugin-spi`**，持有 `PluginRegistry` 并按 Kubernetes GVR（Group / Version / Resource）风格实施**动态发现、动态鉴权分级与动态路由分发**，**严禁**反向依赖任何具体能力引擎（如 `rena-world-*`）或业务扩展实现。
3. **兼容适配与主标准分离**：原有 `crates/rena-fuseki` 明确收敛定位为 **Apache Jena Fuseki 协议兼容适配插件**（`PluginKind::Compat`），用于保障上游图谱工具与老客户端无感迁移，**不再作为 Rena 平台主入口架构标准**；自研统一网关（`rena-apiserver`）直接内置平台原生 **`/v1/datasets` 数据集全生命周期控制面**（不依赖可卸载的 Fuseki 兼容层），未来新增原生接口全部归入自研统一标准 **`rena-api/1`**（见 [自研统一 API 与 MCP 网关标准](api/rena-api-standard.md)）。
4. **单源双协议暴露（HTTP + MCP 同源分派）**：扩展插件声明 `ResourceSpec` / `OperationSpec` 时，可在同一份操作定义上挂载可选的 `McpToolSpec`（含结构化 JSON Schema）；HTTP 请求与统一 `/mcp` 请求经由同一个 `PluginRegistry` 路由解析并进入同一个 `ApiExtensionPlugin::handle(PluginRequest)`，杜绝逻辑双写与契约漂移。
5. **纯轻量化 SPI 零污染约束**：`crates/rena-plugin-spi` 仅允许依赖 `serde`、`serde_json` 与 `thiserror`，严禁引入 `tokio`、`axum`、`rmcp`、`reqwest`、`rustls` 或任何 `rena-*` 内部 crate，使 L0–L4 与 L5–L7 各层都能以近零编译成本安全接入。

---

## 二、全平台分层依赖架构

```mermaid
flowchart TB
    subgraph L7["L7 · 唯一二进制装配根 (Unified Binary)"]
        CLI["crates/rena (`rena serve / load / migrate / restore`)"]
    end

    subgraph L4GW["L4 · 统一网关与安全控制面"]
        GW["crates/rena-apiserver (原生 /v1/datasets + /v1/* + 统一 /mcp · Issue #80/WP-P0-0b)"]
        COMPAT["crates/rena-fuseki (Apache Jena Fuseki Compat 适配插件 · 默认随主服务挂载)"]
        SEC["crates/rena-server (Auth / ACL / RateLimit / Cluster)"]
    end

    subgraph SPI["插件注册中心与纯轻量化契约 (Pure SPI)"]
        PSPI["crates/rena-plugin-spi (`rena-plugin/1` · PluginRegistry · GVR 路由)"]
    end

    subgraph L6["L6 · 业务扩展与引擎装配层"]
        CPLUGIN["crates/rena-plugin-causal (Extension: causal/v1/branches · rena.causal.branches · DatasetRegistry)"]
        WAPI["crates/rena-world-api (WorldEngine 组合根 · CausalEpisodeSession)"]
    end

    subgraph L5["L5 · 世界因果引擎内核与 7 类 L5b 能力插件"]
        WSPI["crates/rena-world-spi (ON-HDS SPI · 重导出 rena-plugin-spi)"]
        WKERN["crates/rena-world-kernel (极薄因果编排核)"]
        WPLUG["7 类 L5b 能力插件 (store-mem / store-rdf / ode / epistemic / planner / policy / compiler)"]
    end

    subgraph L03["L0–L3 · 原生 RDF / SPARQL / SHACL / Storage 内核"]
        CORE["rena-rdf / rena-storage / rena-sparql / rena-shacl / rena-owl / rena-oag / rena-action / rena-neurosym"]
    end

    CLI --> GW
    CLI --> COMPAT
    CLI --> SEC
    CLI --> PSPI
    CLI -. "按插件清单装配 · 零耦合内核细节" .-> CPLUGIN

    GW --> PSPI
    SEC --> GW
    COMPAT --> CORE
    COMPAT --> PSPI

    CPLUGIN --> PSPI
    CPLUGIN --> WAPI
    WAPI --> PSPI
    WAPI --> WKERN
    WAPI --> WPLUG
    WKERN --> WSPI
    WPLUG --> WSPI
    WSPI --> PSPI
    WPLUG -. "仅 rena-world-store-rdf 桥接底座" .-> CORE
```

---

## 三、插件清单（`PluginManifest`）与分类协议

### 1. 标准清单结构（`rena-plugin/1`）

所有插件均须实现基础 trait `RenaPlugin`，并在启动注册期返回不可变 `PluginManifest` 与实时健康状态 `PluginHealth`：

| 字段 | 类型 | 格式与不变量约束 |
| --- | --- | --- |
| `contract` | `String` | 固定值 `"rena-plugin/1"`（常量 `PLUGIN_CONTRACT_V1`） |
| `id` | `String` | 全局唯一插件标识，满足 `^[a-z][a-z0-9]*(?:[.-][a-z0-9]+)*$`（长度 `1..=128`，如 `rena.store.rdf`） |
| `group` | `String` | 所属能力/API 组名，满足 `^[a-z][a-z0-9-]*$`（长度 `1..=64`，如 `storage`、`causal`） |
| `version` | `String` | 规范版本号，满足 `^v[0-9]+(?:(?:alpha|beta)[0-9]+)?$`（如 `v1`、`v1alpha1`、`v1beta1`） |
| `kind` | `PluginKind` | 三选一：`capability` / `extension` / `compat` |
| `summary` | `String` | 非空人类可读职责摘要 |
| `capabilities` | `Vec<String>` | 对外声明的能力标签列表（用于能力发现与依赖解析，禁止空白项） |
| `dependencies` | `Vec<String>` | 运行前置依赖列表（可填另一插件 `id` 或能力标签，禁止空白项） |

### 2. 三类插件职责与注册途径

| 类别（`PluginKind`） | 职责定位 | 注册入口 | 发现面曝光 |
| --- | --- | --- | --- |
| **`Capability`** | 引擎内部可插拔能力实现（存储、动力学求解器、四值认知、规划器、决策策略、编译器） | `PluginRegistry::register_plugin` | `GET /v1/plugins` 清单与健康检查 |
| **`Extension`** | 对外暴露 GVR 资源组与同名 MCP 工具的业务能力扩展 | `PluginRegistry::register_extension` | `GET /v1/plugins`、`GET /v1/api`、`GET /v1/api/{g}/{v}`、动态路由与统一 `/mcp` |
| **`Compat`** | 兼容外部既有生态的协议适配层（如 `rena-fuseki`） | `PluginRegistry::register_plugin`（按需伴随兼容挂载） | `GET /v1/plugins` 状态可见，保留原兼容前缀（如 `/dataset/{ds}/*`） |

### 3. 注册表原子校验规则（Fail-Closed）

`PluginRegistry` 在注册与启动自检期强制执行以下不变量，任何一项冲突立即拒绝注册并阻止半装配：
1. **清单合法性校验**：`contract`、`id`、`group`、`version`、`summary` 与条目空白全部严格核对；试图将 `Extension` 塞入 `register_plugin` 或将非 `Extension` 塞入 `register_extension` 一律报错。
2. **全局唯一性校验**：禁止重复 `manifest.id`；扩展插件禁止重复 `(group, version)`；同一 `(group, version)` 内禁止重复资源名与归一化参数路径冲突（例如 `/branches/{branch}` 与 `/branches/{id}` 归一化同为 `/branches/{*}`，同 HTTP 动词下判定 `DuplicateRoute`）；全网关范围内禁止重复 `operation.id` 与冲突的 `mcp_tool.name`。
3. **依赖拓扑完备性校验**：调用 `PluginRegistry::validate_dependencies()` 时，每个插件声明的 `dependencies` 条目必须命中某个已注册插件的 `id` 或 `capabilities` 标签，否则返回 `PluginError::MissingDependency`。
4. **生命周期健康检查**：插件通过 `health() -> PluginHealth` 上报 `ready` / `degraded { reason }` / `unavailable { reason }` 与可选结构化明细（`details`），供 `/v1/health` 与 `/v1/plugins` 聚合感知。

---

## 四、扩展插件双协议路由模型（HTTP GVR + MCP）

扩展插件实现 `ApiExtensionPlugin`，通过 `resources() -> Vec<ResourceSpec>` 声明自己的资源树与操作清单：

- **资源元数据（`ResourceSpec`）**：包含 `name`（复数资源名，如 `branches`）、`singular`（如 `branch`）、`scope`（`global` / `dataset` / `both`——此处为 Rust SPI 资源挂载粒度枚举 `ResourceScope`，非被废除的游离路径 `Scope`；统一收口至唯一三层隔离树 `Tenant -> Dataset -> Branch`，废除游离 `scope` 目录概念并严禁扩展插件绕过 `DatasetRegistry` 在磁盘私建无主存储目录）、`subresources` 与 `operations`。
- **操作定义（`OperationSpec`）**：绑定 `id`、`http_method`（`GET`/`POST`/`PUT`/`PATCH`/`DELETE`）、相对路径模板 `path_template`（静态段优先于 `{param}` 参数段，拒绝 `..` 与空段）、ACL 权限级别 `ApiOp`（`Read` / `Write` / `Admin`）以及可选的 `McpToolSpec`（工具名须满足 `^[a-zA-Z0-9_-]{1,64}$`，`input_schema` 须为 `"type": "object"` 的合法 JSON Schema）。
- **传输无关请求信封（`PluginRequest` / `PluginResponse`）**：网关完成认证、ACL、参数解析与路径提取后，统一构造 `PluginRequest`（含 `caller`、`transport`、`path_params`、`query_params`、`body`）转入 `ApiExtensionPlugin::handle`，确保 HTTP 与 MCP 行为严格同源。

---

## 五、进程外扩展聚合协议边界（预留演进）

为使后续接驳外部独立服务（例如重型 Python/CUDA 求解器或企业专有连接器，类似 Kubernetes `APIService` 聚合层）无需推翻本标准，所有进程内 `ApiExtensionPlugin` 均围绕纯 JSON 请求/响应信封建模：
- 进程外聚合网关只需实现一个薄代理 `ApiExtensionPlugin`，在启动期向核心注册一份远程 `PluginManifest` 与 `ResourceSpec[]` 描述符，并在 `handle(PluginRequest)` 中将序列化后的 `PluginRequest` 通过受白名单校验的本地/TLS 通道转发到外部代理端点（由代理统一接管认证传递与错误信封映射），`rena-apiserver` 的路由、发现、ACL 与 `/mcp` 工具聚合机制**零代码改动**。

---

## 六、既有 7 个 L5b 能力插件合规清单（Issue #79 已落地）

ON-HDS 核心引擎下全部 7 个 L5b 能力 crate 与装配入口已按本标准完成 `RenaPlugin` 合规改造，均可通过 `WorldEngine::register_capability_plugins(&mut registry)` 一键注册并通过依赖校验：

| 所在 Crate | 实现类型 | 插件 ID | `group` | 核心能力标签（`capabilities`） | 声明依赖（`dependencies`） |
| --- | --- | --- | --- | --- | --- |
| `rena-world-store-mem` | `MemoryWorldStore` | `rena.store.memory` | `storage` | `world-store`, `world-store:memory`, `cow-branch` | 无 |
| `rena-world-store-rdf` | `RdfWorldStore<D>` | `rena.store.rdf` | `storage` | `world-store`, `world-store:rdf`, `sparql-query`, `disk-persistence` | 无 |
| `rena-dynamics-ode` | `Rk4HybridDynamicsKernel` | `rena.dynamics.ode` | `dynamics` | `dynamics-kernel`, `dynamics:ode-rk4`, `zero-crossing`, `dimensional-check` | 无 |
| `rena-world-epistemic` | `DefaultEpistemicEngine` | `rena.epistemic.truth4` | `epistemic` | `epistemic-engine`, `truth4`, `non-interference` | 无 |
| `rena-world-epistemic` | `DefaultActionGrounder` | `rena.epistemic.grounder` | `epistemic` | `action-grounder` | 无 |
| `rena-world-planner` | `BeamHybridPlanner` | `rena.planner.beam` | `planner` | `hybrid-planner`, `beam-search`, `bottleneck-core`, `bifurcation-probe` | `dynamics-kernel`, `epistemic-engine`, `action-grounder` |
| `rena-world-policy` | `UtilityLookaheadPolicy` | `rena.policy.utility-lookahead` | `policy` | `decision-policy`, `policy:utility-lookahead` | 无 |
| `rena-world-policy` | `RuleBaselinePolicy` | `rena.policy.rule-baseline` | `policy` | `decision-policy`, `policy:rule` | 无 |
| `rena-world-policy` | `PointwiseCalibratedPolicy` | `rena.policy.pointwise-calibrated` | `policy` | `decision-policy`, `policy:pointwise-calibrated` | 无 |
| `rena-world-policy` | `SafeTlsLlmPolicy` | `rena.policy.tls-llm` | `policy` | `decision-policy`, `policy:tls-llm` | 无 |
| `rena-world-compiler` | `ProgressiveWorldCompiler` | `rena.compiler.progressive` | `compiler` | `world-compiler`, `progressive-l0-l2`, `alpha-anonymize` | 无 |

---

## 七、工程架构红线（由 `world-arch-check.mjs` 自动守卫）

1. **插件 SPI 纯度（`plugin-spi-purity`）**：`rena-plugin-spi` 严禁依赖任何内部 `rena-*` crate，严禁引入网络、异步运行时或外部执行框架（`tokio` / `axum` / `rmcp` / `reqwest` / `rustls` / `ort` / `hyper` / `tonic` / `libloading` / `tokenizers`），单文件 `≤ 600` 行、总源码 `≤ 2,500` 行。
2. **世界 SPI 与内核倒置（`spi-purity` / `kernel-dip`）**：`rena-world-spi` 仅允许内部依赖 `rena-rdf` 与 `rena-plugin-spi`；`rena-world-kernel` 仅允许内部依赖 `rena-world-spi` 与 `rena-rdf`。
3. **网关与底座隔离（`L0-L4-no-reverse-dep` / `L7-no-direct-world-dep` / `apiserver-clean-gateway`）**：`rena-fuseki`、`rena-apiserver`、`rena` 及 L0–L4 数据库内核**严禁**依赖 `rena-world-*` 或 `rena-dynamics-*`；`rena-apiserver` 内部仅允许依赖 `rena-plugin-spi`。
4. **同层插件与扩展隔离（`plugin-isolation` / `extension-plugin-boundary` / `single-binary-root`）**：L5b 插件间严禁横向依赖；扩展插件 `rena-plugin-*` 仅允许依赖 `rena-plugin-spi` / `rena-world-api` / `rena-world-spi` / `rena-rdf` / `rena-storage`；全仓仅允许 `rena`（`crates/rena`）作为唯一可执行服务端入口（禁止 `rena-*-server`）。

## 关联权威文档

- 统一网关 HTTP / MCP 端点标准：[Rena 自研统一 API 与 MCP 网关标准（v1）](api/rena-api-standard.md)
- ON-HDS 核心设计：[Rena 插件式世界因果引擎（ON-HDS）核心架构与 SPI 规范](rena-world-engine.md)
- 系统总架构与模块职责：[rena 系统架构设计说明书](系统架构.md) · [活规格总览索引](../../specs/README.md)
