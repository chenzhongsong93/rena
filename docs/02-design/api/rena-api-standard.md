# Rena 自研统一 API 与 MCP 网关标准（v1 / `rena-api/1`）

> **文档权威定位**：本文档定义 **Living Ontology（活态本体）**平台（内核代号 **ON-HDS**）自研统一网关（`rena-apiserver`）的 **REST API 寻址规范、GVR `Build-In` / `Build-With` 插件发现协议、统一错误信封、Fail-Closed 鉴权映射、以及统一 MCP 聚合接入标准**，与 [Rena 插件架构与注册协议标准（`rena-plugin/1`）](../rena-plugin-standard.md) 互为表里，顶层概念与架构边界见 [概念对齐](../../00-charter/概念.md) 与 [ON-HDS 核心架构](../rena-world-engine.md)。
>
> **实施分期声明**：本标准中的传输无关请求/响应信封、GVR 路由解析算法与工具元数据模型（`crates/rena-plugin-spi`）已在 **Issue #79** 落地；自研统一 HTTP/MCP 运行时网关 `crates/rena-apiserver`、`rena-fuseki` 兼容开关装配（`--compat-fuseki` / `--disable-plugin`）及 `crates/rena-plugin-causal` 首个原型已在 **Issue #80–#82** 落地并通过实测。
>
> **2026-11-28 架构收口与 `WP-P0-0b` 落地状态（`DEC-021`）**：平台唯一隔离树收敛为极简三层 **`Tenant -> Dataset -> Branch`**（底层存储切面为同库 W3C `Default Graph` + `Named Graph`），已在 **`WP-P0-0b`（Issue `#109`）** 完成工程代码与用户文档全量切换：在 `rena-apiserver` 补齐平台原生 **`/v1/datasets`** 全生命周期控制面（及 6 个 `datasets_v1_*` 工具）、将 GVR 隔离路径收口为 `/datasets/{dataset}`（不存在库或已删默认库 100% Fail-Closed 返回 `404`）、`crates/rena-plugin-causal` 简并收口为直挂 `Dataset` 的 **`causal/v1/branches`**（15 个同源操作，CoW `(Adds, Deletes)` 增量视图 + `init`/`fork` 最小 W3C `PROV-O` 血缘）；既有 W3C `/dataset/{ds}/*` 与 `/$/datasets/{ds}/rulesets*` 标准端点保持零回归并与统一网关共享唯一 `DatasetRegistry`。

---

## 一、双网关定位：自研主标准 vs Fuseki 兼容适配层

| 组件 | 协议角色 | 装配模式 | 长期职责 |
| --- | --- | --- | --- |
| **`rena-apiserver`** | **Rena 原生自研统一网关（主标准）** | 在唯一二进制 `rena serve` 中常驻主挂 | 提供 `/v1/health`、`/v1/plugins`、`/v1/api` 发现、**原生 `/v1/datasets` 数据集全生命周期控制面**、**单 `v1` 主推荐业务入口 `/v1/datasets/{dataset}/{group}/...`**（自动路由至 `preferred_version`）及显式多版本 GVR `/v1/api/{group}/{version}/...`，并提供统一进程级 `/mcp`（Streamable HTTP）与可选 `--mcp-stdio` |
| **`rena-fuseki`** | **Apache Jena Fuseki 兼容适配层（`Compat`）** | 默认以兼容插件形式挂载于统一二进制，可通过启动开关停用 | 保持既有 `/dataset/{ds}/query`、`/sparql`、`/update`、`/data`、`/shacl`、`/agent/*` 与 `/dataset/{ds}/mcp` 向后兼容（`/$/datasets*` 在保留期降级为同一底层 `DatasetRegistry` 的薄封装），保障老消费方与 W3C 客户端无缝迁移 |

核心纪律：**全仓仅有一个可执行二进制 `rena`（`crates/rena`）**；新增任何平台原生能力一律以 `Extension` 插件接入 `rena-apiserver` 标准协议体系，不再往 Fuseki 兼容层追加非 W3C 的平台控制接口，亦不因未来卸载 `--compat-fuseki=false` 而丧失数据集管理能力。

---

## 二、统一 HTTP 协议标准（`/v1/*`）

### 1. 平台公共发现与原生数据集控制面（`Global` / `Admin`）

| 方法与路径 | ACL 级别 | 返回体与语义 |
| --- | --- | --- |
| `GET /v1/health` | 探活豁免（仅健康态汇总） | 汇总网关总体状态（`ok` / `degraded`）与各已注册插件 `PluginHealth` 计数及降级明细 |
| `GET /v1/plugins` | `Read` / `Admin` | 返回 `PluginInventoryEntry[]`（`manifest`、`health`、`api_resources_count`），完整列出 `Capability`、`Extension` 与 `Compat` 插件 |
| `GET /v1/api` | `Read` | 返回 `ApiGroupSummary[]`（每个已注册扩展 `group` 及其支持 `versions` 与 `preferred_version`） |
| `GET /v1/api/{group}/{version}` | `Read` | 返回 `ApiVersionDiscovery`（`protocol: "rena-api/1"`、`plugin_id`、该版本声明的全部 `ResourceSpec` 与 `McpToolSpec` 发现清单） |
| `GET /v1/datasets` | `Read`（按权限过滤可见库） | 列举当前可见 `Dataset` 清单（含存储引擎类型、快照版本与活态分支摘要） |
| `POST /v1/datasets` | `Admin` | 创建数据集（JSON 请求体：`{"name", "storage", "unionDefaultGraph?"}`，取代 Fuseki `?dbName=&dbType=` 风格） |
| `GET /v1/datasets/{dataset}` | `Read` | 查询单库元信息、存储格式、快照版本与分支清单（不存在返 `404`） |
| `DELETE /v1/datasets/{dataset}` | `Admin` | 注销/删除指定 `Dataset`（按规则清理或标记摘除，不存在返 `404`） |
| `POST /v1/datasets/{dataset}/compact` | `Admin` | 触发单数据集存储整理与校验 |
| `POST /v1/datasets/{dataset}/backup` | `Admin` | 触发单数据集在线自包含快照备份（`.rnbk`；集群形态限 leader，非 leader 返 `409`） |

### 2. GVR 动态插件路由规范（三层隔离收口：`Tenant -> Dataset -> Branch`）

参考 Kubernetes API Group/Version/Resource 路由模式，并严格绑定 Rena 唯一逻辑库锚点 **`Dataset`**，统一定址两类动态入口：

- **全局资源（`ResourceScope::Global`）**：
  - `GET|POST|PUT|PATCH|DELETE /v1/api/{group}/{version}/{*relative_path}`
- **数据集级资源（`ResourceScope::Dataset` / `ResourceScope::Both`）**：
  - **主推荐单 `v1` 快捷入口（`#203` 全插件通用）**：`GET|POST|PUT|PATCH|DELETE /v1/datasets/{dataset}/{group}/{*relative_path}` —— 网关经 `PluginRegistry::preferred_version(group)` 自动解析该扩展组的最高优选版本（例如 `/v1/datasets/{ds}/lo/...` → `lo/v1`、`/v1/datasets/{ds}/causal/...` → `causal/v1`）；保留内置控制子路径 `compact`、`backup`，`ResourceScope::Global` 资源与未注册 `group` 一律拒绝（OpenAPI `x-rena-scope: "dataset_shortcut"`、`x-rena-preferred-route: true`）。
  - **显式多版本规范路径（100% 向后兼容）**：`GET|POST|PUT|PATCH|DELETE /v1/api/{group}/{version}/datasets/{dataset}/{*relative_path}`，用于显式锁定旧版本（如多版本共存时指定 `v1`）或与 `GET /v1/api/{group}/{version}` 发现清单一一对应。
  - **默认库省略简写（仅 `Both`）**：当资源声明 `Both` 时允许使用 `/v1/api/{group}/{version}/{*relative_path}`，绑定至进程唯一默认库 `default`（由 `--dataset-name` 指定）。
  - **Fail-Closed 库存在性铁律**：显式指定未注册的 `{dataset}`（例如 `/v1/datasets/missing/causal/branches` 或 `/v1/api/causal/v1/datasets/missing/branches`），或简写时默认库 `default` 未注册/已被删除，**一律立即返回 `404 not_found`——严禁静默回退到 `default` 库，亦严禁扩展插件绕过 `DatasetRegistry` 在磁盘私建游离目录**。

**动态路由匹配优先级与安全规则**：
1. 路径安全归一化拒绝任意空段（`//`）、`.` 与 `..` 路径穿越段，以及非法尾斜杠。
2. `PluginRegistry::resolve_http` 在同一 `(group, version, method)` 下按段逐级竞争：**静态字面量段数多者胜出**，静态数相同时**靠前静态段优先**（例如 `/branches/summary` 确定优先于 `/branches/{branch}`）。
3. 任何未注册路径、`ResourceScope` 模式不匹配（如仅 `Global` 的资源被以 `/datasets/{dataset}/...` 访问）均返回 `None`，由网关 **Fail-Closed 拒绝**（ACL 阶段返回 `403 unclassified` 或路由阶段返回标准 `404 not_found`）。

### 3. 统一 Auth 与 Fail-Closed ACL 规则

当开启认证与访问控制时，`/v1/*` 请求先提取并校验 `VerifiedUser`（`tenant`, `user`），再向 `PluginRegistry::classify_http_op`（或 `/v1/datasets*` 原生路由分类器）查询目标操作声明的 `ApiOp`（`Read` / `Write` / `Admin`）：
- 未命中已注册操作 → **立即拒放（`403`）**，绝不漏放进入插件 handler；
- 命中后直接以 **`(tenant, user, dataset, ApiOp)`** 四元组核对 `DatasetAcl` 授权策略（全局路由且未显式指定 `{dataset}` 时，省略前缀指向 `"default"` 或按全局管理规则判定），通过后才构造 `PluginCaller { tenant, user, authenticated }` 下发插件；
- 插件自身可在此基础上按逻辑分支或业务主体追加细粒度权限守卫（例如角色视角非干涉隔离）。

### 4. 统一 JSON 错误信封

所有网关与扩展插件失败响应统一返回结构化 JSON 错误体（替代散落纯文本错误）：

```json
{
  "error": {
    "code": "cas_conflict",
    "message": "expected head digest does not match current branch head",
    "status": 409,
    "details": {
      "expected_head": "...",
      "actual_head": "..."
    }
  }
}
```

典型状态码语义映射：`400 bad_request`、`401 unauthorized`、`403 forbidden`、`404 not_found`、`409 conflict`、`422 unprocessable_entity`、`501 not_implemented`、`503 service_unavailable`。

---

## 三、统一 MCP 协议标准（`rmcp 3.2.0`）

1. **进程级统一入口**：自研网关原生挂载 `POST|GET|DELETE /mcp`（基于官方 `rmcp` `StreamableHttpService` + `LocalSessionManager` + `--mcp-allowed-hosts` DNS rebinding 防护）。
2. **兼容入口协同**：既有 Fuseki 兼容端点 `/dataset/{ds}/mcp` 保留既有 OAG 工具兼容直至按 P3 计划退场，关闭 `--compat-fuseki=false` 时统一从二进制路由表摘除兼容面，不破坏主网关 `/mcp` 服务。
3. **动态工具命名、统一隔离参数与结构化契约**：
   - 工具命名遵循 `<group>_<version>_<resource>_<action>`，严格符合 `^[a-zA-Z0-9_-]{1,64}$`（如 `causal_v1_branches_step`；面向 `agent` 档的 7 黄金意图原语收敛为 `world_dataset` / `world_context` / `world_stage` / `world_rehearse` / `world_commit` / `world_plan` / `world_timeline`）；
   - 全部数据集绑定工具统一以 **`dataset`**（省略时默认 `"default"`，显式传不存在库名返 `404`）与 **`branch`**（缺省 `"main"`）作为公共隔离参数（不再接受模糊 `scope` 或冗余 `space`）；同时暴露平台原生控制面工具供 `admin` 档管理数据集生命周期；
   - 每个注册工具必须附带完整的 `"type": "object"` JSON Schema（原生支持嵌套 JSON 对象、数组、数值与布尔值），彻底解除旧版 MCP 仅支持扁平字符串的限制。
   - **单源分派**：`call_tool` 先按工具声明的 `ApiOp` 走同一套 Auth/ACL 检查，再将参数转为 `PluginRequest { transport: RequestTransport::Mcp, ... }` 交给 `ApiExtensionPlugin::handle`；工具执行级错误映射为 `CallToolResult::error`（`is_error = true`）承载统一 JSON 错误信封，协议/参数合法性错误按 JSON-RPC `ErrorData` 返回，JSON 结果同步写入 `content` 文本与 `structured_content`。

---

## 四、通用因果风洞分支扩展规范：`causal/v1/branches`（直挂 `Dataset` 目标标准）

> **架构裁决与实施进展（`DEC-021` / `WP-P0-0b`）**：
> - **唯一共享架构**：取消多余中间容器，让所有 Living Ontology 因果推演与“因果风洞（Causal Wind Tunnel）”分支直接挂在唯一的 **`Dataset`** 之下，**同一 `Dataset` 内静态 RDF/SPARQL/SHACL/OWL 与活态分支共享底层 `DatasetRegistry` 与存储真相源，并通过 CoW 增量 $E=(B\setminus D)\cup A$ 零拷贝衍生分支**，直接纳入 `/v1/datasets` 的配额、ACL、在线备份与 Raft 复制边界。
> - **W3C 标准映射与阶段分工**：W3C RDF 1.2 仅定义了静态 `Dataset` 与 `Default/Named Graph`，未标准化 Git 式可变分支；`Branch` 是 Rena 在 W3C `Dataset` 之上的轻扩展**可变分支句柄**（`rena:Branch`，指向当前 `head` 快照）。`WP-P0-0b` 已落地 `causal/v1/branches` 全 15 个 HTTP+MCP 操作、`(Adds, Deletes)` 增量与 `init`/`fork` W3C `PROV-O` 血缘写入；`step`/`mutate` `PROV-O` 增量写盘、`v2:` schema digest 与 `LruCache` 随 `WP-P0-1` 继续闭环。

为兼顾**文字叙事虚拟世界（小说 / 剧本杀 / 密室逃脱 / 游戏剧情）**与**科研/工业/商业决策数字孪生场景**的统一演进，核心业务扩展插件由 `crates/rena-plugin-causal`（`CausalBranchesPlugin`）提供并原生复用 `DatasetRegistry`（支持内存与磁盘持久化、`Focus/DomainProfile/MechanismPatch` 按分支演进）：

- **清单标识**：`id = "rena.causal.branches"`、`group = "causal"`、`version = "v1"`、`kind = "extension"`、`scope = ResourceScope::Both`、`dependencies = ["world-store", "dynamics-kernel", "epistemic-engine", "action-grounder", "hybrid-planner"]`。
- **HTTP 与 MCP 单源接口契约**（主推荐单 `v1` 基路径 `/v1/datasets/{dataset}/causal`，显式 GVR 路径 `/v1/api/causal/v1/datasets/{dataset}` 100% 向后兼容；省略 `/datasets/{dataset}` 简写 `/v1/api/causal/v1/...` 默认指向已注册 `default` 库）：

| 能力领域 | HTTP 动态路径（主推荐 `/v1/datasets/{dataset}/causal` · 兼容 `/v1/api/causal/v1/datasets/{dataset}`） | 统一 `/mcp` 工具名（参数含 `dataset?`, `branch`） | ACL 级别 | 说明 |
| --- | --- | --- | --- | --- |
| 活态分支生命周期 | `POST /branches`<br>`GET /branches`<br>`GET /branches/{branch}`<br>`DELETE /branches/{branch}`<br>`POST /branches/{branch}/fork` | `causal_v1_branches_init`<br>`causal_v1_branches_list`<br>`causal_v1_branches_get`<br>`causal_v1_branches_delete`<br>`causal_v1_branches_fork` | `Write`<br>`Read`<br>`Read`<br>`Write`<br>`Write` | 在选定 `Dataset` 上初始化主线（`main`）或按 CoW 增量分叉新因果风洞分支（支持 `MechanismBundle`、`rena-narrative-world/1` 声明式草案或聚焦配置） |
| 底层图查 | `POST /branches/{branch}/sparql` | `causal_v1_branches_sparql` | `Read` | 在指定分支视图（叠加该分支增删层与同库基线图）上执行只读 SPARQL 查询 |
| 视角与推演 | `GET /branches/{branch}/actors/{actor}/view`<br>`GET /branches/{branch}/actors/{actor}/actions`<br>`POST /branches/{branch}/rehearse`<br>`POST /branches/{branch}/step` | `causal_v1_branches_actor_view`<br>`causal_v1_branches_actor_actions`<br>`causal_v1_branches_rehearse`<br>`causal_v1_branches_step` | `Read`<br>`Read`<br>`Read`<br>`Write` | 严格非干涉视角投影、合法动作实例化、无副作用前瞻预演与带 `expected_head` CAS 原子步进 |
| 规划与审计 | `POST /branches/{branch}/plan`<br>`POST /branches/{branch}/audit` | `causal_v1_branches_plan`<br>`causal_v1_branches_audit` | `Read`<br>`Read` | 混合搜索破局 / 可解性验证 / `BottleneckCore` 防软锁诊断与草稿防吃书/防剧透审计 |
| 动态演化 | `POST /branches/{branch}/mutate`<br>`POST /branches/{branch}/patches/validate`<br>`POST /branches/{branch}/patches/promote` | `causal_v1_branches_mutate`<br>`causal_v1_branches_patch_validate`<br>`causal_v1_branches_patch_promote` | `Write`<br>`Read`<br>`Write` | 运行期原子增改三元组/属性/认知断言、`rena-narrative-mutation/1` 演进与 Tier-2 机制补丁三段沙箱联合提交 |

### 声明式建支与运行期原子演进契约（#81 延续并对齐单库模型）

1. **`POST /branches` / `causal_v1_branches_init`**：
   - 接收 `"narrative"` 字段（或 `"draft"` 中指定 `"contract": "rena-narrative-world/1"`），支持声明式六大叙事原语（`actors` / `locations` / `doors` / `items` / `clues` / `timers`）、自定义动作/流/阈值以及可选标准动作集（`movement`、`inventory`、`locks`、`epistemic`）；不支持的 `draft.contract` 返回 `400 bad_request`；所引 `dataset` 不存在返 `404 not_found`。
2. **`POST /branches/{branch}/mutate` / `causal_v1_branches_mutate`**：
   - 在既有 `set_doubles` / `turtle_inserts` / `new_time` 基础上，支持 `set_properties`、`cognition_adds`、`narrative_mutation`（`contract: "rena-narrative-mutation/1"`，可原子追加角色/房间/门/道具/线索/断言与动态倒计时器）、`mechanism_patch` 与 `config`。
   - 当请求产生机制补丁（含 `add_timers` 编译产物或显式 `mechanism_patch`）时，内核通过 `promote_evolution_step` 在 `base_delta` 应用后的 `ScratchWorld` 上执行三段沙箱检验并单次 CAS 提交：若补丁不安全或存在量纲/数值发散，整次 `mutate` 返回 `400 bad_request` 且分支 `head_digest` 与状态零污染；提交成功后随该 `Dataset` 事务与 `:schema` 锚点图原子落盘持久化。

---

## 五、目录归属说明

本标准位于 `docs/02-design/api/` 共享合同目录：
- [接口文档](接口文档.md)继续维护数据库/W3C 与存量运行时接口合同；
- [公共因果运行时](公共因果运行时.md)与 [受约束数值动作](guarded-numerical-actions.md)继续维护各自独立合同域；
- 上游架构总览与插件注册协议见 [Rena 插件架构与注册协议标准（`rena-plugin/1`）](../rena-plugin-standard.md)。
