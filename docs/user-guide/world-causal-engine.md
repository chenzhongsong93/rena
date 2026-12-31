# Rena 统一服务端与 ON-HDS 世界因果引擎指南（v0.10.5）

> **产品定位**：Rena 是原生知识图谱数据库与通用世界因果推演平台（**ON-HDS v2**：Ontology-Native Hybrid Dynamical System）。**v0.10.5 在 v0.10.4 服务端完整开箱即用的基础上继续推进性能倍增（`#138`/`#139`）与静态主体发现契约（`#140`）**：以唯一二进制 **`rena serve`** 同时提供自研统一 HTTP REST + **OpenAPI 3.1.0** 网关（`rena-api/1`）、进程级统一 `/mcp`（`rmcp 3.12.0` Streamable HTTP，收敛为 **7 枚黄金 MCP 原语** + `OagToolsPlugin` + `DEC-016` 主体夹紧）、内置 `#panel=workbench` Web 控制台以及可选 Fuseki 兼容挂载，支持连续 ODE（`Aux`/`Lookup`/`delay1/3`/`Rk4`/`Rk45`）、8 态 `:proposals` 审阅流、三视角非干涉投影、`ActionType` 单源双路、per-dataset 配额 GC 与 `rena:paramIsActor` 显式主体参数绑定，其他领域扩展插件统一按 [插件开发指南](howto/plugin-development.md) 接入。
>
> **参考入口**：统一 API 与文档索引见 [用户文档首页](index.md) 与 [API 与 MCP 网关参考](api-reference.md)；标准符合性与复演套件见 [标准符合性](standards.md)。
>
> **三层隔离模型（`DEC-021`）**：全平台统一采用 **`Tenant -> Dataset -> Branch`**、原生 `/v1/datasets` 控制面与直挂 `Dataset` 的 `causal/v1/branches`；同一 `Dataset` 内静态 RDF/SPARQL/SHACL 与活态 CoW `(Adds, Deletes)` 分支共享 `DatasetRegistry`，每次 `init`/`fork` 自动写入 W3C **`PROV-O`** 血缘三元组，显式指定不存在 `{dataset}` 或默认库缺失时 Fail-Closed 返回 `404`。标准契约见 [rena-api-standard.md](../02-design/api/rena-api-standard.md)。

---

## 一、开箱即用：统一服务端 HTTP + MCP 快速上手

### 1. 启动唯一服务端二进制（启用磁盘持久化）

```powershell
# 默认同时挂载统一网关（/v1/* + /mcp）与 Fuseki 兼容层；加 --compat-fuseki=false 可关闭兼容端点
cargo run --offline -p rena -- serve --port 3080 --storage disk --dir ./rena-world-data --compat-fuseki=false
```

健康检查与动态发现（规范详见 [rena-api-standard.md](../02-design/api/rena-api-standard.md)）：

```bash
curl -s http://127.0.0.1:3080/v1/health
curl -s http://127.0.0.1:3080/v1/plugins
curl -s http://127.0.0.1:3080/v1/openapi.json
curl -s http://127.0.0.1:3080/v1/api/causal/v1
```

### 2. HTTP 端到端完整闭环（创建 Dataset 与主分支 → 视角隔离 → 步进 → 规划 → 审计 → 运行期演化）

1. **通过原生 `/v1/datasets` 建库并声明式 `rena-narrative-world/1` 初始化 `main` 分支（含房间/门/道具/线索/倒计时器）**：

```bash
curl -s -X POST http://127.0.0.1:3080/v1/datasets \
  -H 'Content-Type: application/json' \
  -d '{"name": "clocktower"}'

curl -s -X POST http://127.0.0.1:3080/v1/api/causal/v1/datasets/clocktower/branches \
  -H 'Content-Type: application/json' \
  -d '{
    "branch": "main",
    "base_ns": "https://rena.dev/jubensha/",
    "narrative": {
      "contract": "rena-narrative-world/1",
      "world_id": "clocktower",
      "prefix": "jb",
      "locations": [{"id": "MainHall"}, {"id": "Study"}],
      "actors": [{"id": "Detective", "location": "MainHall"}, {"id": "Doctor", "location": "Study"}],
      "doors": [{"id": "HallToStudy", "from": "MainHall", "to": "Study", "bidirectional": true, "locked": false}],
      "clues": [{"id": "PoisonVial", "world_truth": "T", "location": "Study", "assertions": [{"holder": "Doctor", "kind": "Observed", "truth": "T"}]}]
    }
  }'
```

2. **非干涉角色视角与左脑混合规划（`plan` / `step` / `audit`）**：

```bash
# Detective 初始看不到 Doctor 私有线索（严格剥离 cog:worldTruth）
curl -s http://127.0.0.1:3080/v1/api/causal/v1/datasets/clocktower/branches/main/actors/jb:Detective/view

# 左脑自动搜索多步可行证人路线（含移动、拿钥匙、合成、搜证、对话共享）或输出 BottleneckCore 软锁原因
curl -s -X POST http://127.0.0.1:3080/v1/api/causal/v1/datasets/clocktower/branches/main/plan \
  -H 'Content-Type: application/json' \
  -d '{"target_expression": "claim(jb:Detective, jb:PoisonVial) == T", "horizon": 5.0}'

# 审计：未获知前抢跑公布线索将被精确阻断（consistent: false）
curl -s -X POST http://127.0.0.1:3080/v1/api/causal/v1/datasets/clocktower/branches/main/audit \
  -H 'Content-Type: application/json' \
  -d '{"actor": "jb:Detective", "revealed_claims": ["jb:PoisonVial"]}'
```

3. **运行期增量演化（`rena-narrative-mutation/1`）与 CAS 步进**：

```bash
# 原子追加新房间、新角色、新线索与动态倒计时器（经三段沙箱检验，unsafe 补丁 400 零副作用回滚；成功后随 Dataset 原子落盘）
curl -s -X POST http://127.0.0.1:3080/v1/api/causal/v1/datasets/clocktower/branches/main/mutate \
  -H 'Content-Type: application/json' \
  -d '{
    "narrative_mutation": {
      "contract": "rena-narrative-mutation/1",
      "add_locations": [{"id": "SecretAttic"}],
      "add_doors": [{"id": "StudyToAttic", "from": "Study", "to": "SecretAttic", "locked": false}],
      "add_timers": [{"id": "AlarmTimer", "property": "alarm_min", "initial": 3.0, "unit": "min", "rate": 1.0, "direction": "down_inclusive", "emit_event": "alarm_fired"}]
    }
  }'

# CoW 零拷贝分叉平行支线（写入 W3C PROV-O 血缘）并步进动作或连续时间（expected_head 防并发覆写）
curl -s -X POST http://127.0.0.1:3080/v1/api/causal/v1/datasets/clocktower/branches/main/fork \
  -H 'Content-Type: application/json' -d '{"target_branch": "whatif"}'
curl -s -X POST http://127.0.0.1:3080/v1/api/causal/v1/datasets/clocktower/branches/whatif/step \
  -H 'Content-Type: application/json' -d '{"advance_horizon": 3.5}'
```

### 3. 统一 MCP 客户端接入配置（`POST /mcp`：7 枚黄金原语 + `OagToolsPlugin`）

`rena serve` 原生暴露进程级 Streamable HTTP `/mcp`，在 `v0.10.4` 中正式收敛为 **7 枚黄金 MCP 原语**（`world_dataset` + 6 枚因果原语，通过 `action` 参数分派对应底层操作，降低 LLM 工具选择熵），同时支持经 `OagToolsPlugin` 将 `--oag-tools-file` 自定义工具桥入统一 `/mcp`：

| MCP 工具名 | 最低 Profile | 支持的 `action` | 用途说明 |
|---|---|---|---|
| `world_dataset` | `author` / `admin` | `list`、`get`、`create`、`delete`、`compact`、`backup`、`quota`、`gc` | 平台 Dataset 生命周期与因果分支配额/GC |
| `world_context` | `agent`（`get`/`sparql` 需 `author`） | `context`（默认）、`view`、`actor_view`、`actor_actions`、`get`、`sparql` | 零侧信道 `PerspectiveSpec` 投影、纯图 PPR 上下文与快照查询 |
| `world_stage` | `agent` | `stage`（默认）、`proposal_submit`、`proposal_query`、`patch_validate` | 揭示暂存/`:quarantine`、8 态 `:proposals` 提交/流转（`verify`/`rehearse`/`reverify`）与补丁沙箱校验 |
| `world_rehearse` | `agent` | `rehearse`（默认）、`audit` | 非破坏性反事实排演与约束审计 |
| `world_commit` | `agent`（`mutate`/`patch_promote` 需 `author`；`proposal_*` 需 `admin`） | `step`（默认）、`mutate`、`patch_promote`、`proposal_approve`、`proposal_reject`、`proposal_commit` | CAS 保护的原子步进、增量演进、补丁晋升与提案审批提交 |
| `world_plan` | `agent` | `plan`（默认） | 混合符号-ODE 证人路径与分岔点（`witnesses` / `bifurcations`）搜索 |
| `world_timeline` | `agent`（`delete` 需 `author`） | `list`（默认）、`init`、`fork`、`merge`、`revert`、`delete` | CoW 时间线分支初始化、分叉、三路合入（`FastForward`/`CommutativeFastRebase`/`Resimulated`）与撤销 |

> **`DEC-016` 主体凭据与三档档案夹紧**：启用认证后，`--auth-principal "[tenant:]user=principal[:max_profile]"` 与 `--auth-file` 决定调用方主体的档案上限 `max_mcp_profile`（未绑定账号默认 Fail-Closed 收紧为 `autonomous_agent:agent`）。客户端可通过请求头 `X-Rena-MCP-Profile` 或 `?profile=` 主动请求降档，最终生效档案单调夹紧为 `min(cred_max, requested)`；`trusted_platform_proxy` 可携带经过网关核验的 `X-Rena-On-Behalf-Of` / `on_behalf_of` 委派字段。

### 4. `v0.10.4` 新增核心特性（ON-HDS v2 · Proposal 工作流 · 三视角 · 配额 GC）

1. **ON-HDS v2 混杂动力学与因果门控**：
   - 支持 `Aux` 中间变量公式、`LookupTable` 分段查表、`delay1` / `delay3` Erlang 延迟、`BoundaryKind` 与 `EquationSpec`，求解器同时支持固定步长 `Rk4` 与自适应步长 `Rk45`（`mana` `t=20` 相对解析解 `56.7667641618` 误差 `< 1e-6`，取代旧 PySD 执行器）；
   - 支持 `st:LeverageLevel` 系统杠杆识别、`:schema v2` 写入期 SHACL 门控、`ec:*` 事件演算区间发射、`analyze_backward_slice` 后向切片与 `FocusBudgetHook`（`Shadow`/`Enforce` 模式 + `SpotlightLease` 聚焦租约，非豁免孤儿/超预算写入返回 `422`）；
   - **`ActionType` 单源双路（`--actions-file`）**：同一 Turtle 声明支持通过 `rena:simulationFacet` 同步编译为 `ActionSchema`（与 `rena:parameterShape` 参数集强一致校验），实现运行时行动与仿真推演同源共用。
2. **8 态 `:proposals` 持久审阅流与安全撤销/合入**：
   - 所有草案与机制补丁落入独立持久子图 `urn:rena:world:{world}:branch:{branch}:proposals`（绕过 `RecordingTx`，支持 `draft`、`verified`、`rehearsed`、`approved`、`committed`、`stale`、`expired`、`rejected` 八态与 `anchored_at` 确定性 TTL）；
   - 支持按 `exec_id` 精确 `revert`、零拷贝分支 `fork` 与三种 `merge` 策略（`FastForward` / `CommutativeFastRebase` / `Resimulated`），并带 `expected_head` CAS 并发写保护（`409`）。
3. **三视角投影（`PerspectiveSpec`）与全套 HTTP REST（27 操作）**：
   - 支持 `Omniscient`（上帝视角）、`Actor { actor }`（严格剥离 `cog:worldTruth` 的角色非干涉视角）与 `Reader { reveal_cursor, revealed_events }`（读者按揭示游标确定性回放视角），配纯图 `POST /branches/{branch}/context` PPR 召回（`<= 200` 节点）；完整 `27` 条 REST 端点与 OpenAPI 3.1.0 见 [api-reference.md §0A](api-reference.md)。
4. **per-dataset 配额保护与确定性 GC + 一体化控制台**：
   - 默认每库最多 `64` 个分支、每分支最多 `256` 个活跃提案（超限 `429`）、单次因果载荷上限 `2 MiB`（超限 `413`），支持启动期 CLI 调参与运行期 `GET|PUT /branches/quota`、`POST /branches/gc` 及控制台 **`/ui/#panel=workbench`**（Branch 控制栏、Proposal Inbox 审校与三视角活态画布）。

```json
{
  "mcpServers": {
    "rena": {
      "type": "streamable-http",
      "url": "http://127.0.0.1:3080/mcp"
    }
  }
}
```

如需给统一网关扩展自己的 HTTP/MCP 资源插件，见 [插件开发快速上手指南](howto/plugin-development.md)；OAG 工具桥接与（已标弃）Fuseki 兼容 MCP 端点的迁移见 [MCP 接入文档](howto/mcp-integration.md)。

---

## 二、七层插件式依赖倒置架构

| 层级 | Crate / 目录 | 职责与核心抽象 | 依赖约束 |
| --- | --- | --- | --- |
| **L7 统一二进制** | [rena](../../crates/rena/Cargo.toml) | 唯一可执行入口（`rena serve`），按配置装配统一网关与所有插件 | 禁直连 `rena-world-*` 内部实现 |
| **L4 统一网关与 SPI** | [rena-apiserver](../../crates/rena-apiserver/Cargo.toml) / [rena-plugin-spi](../../crates/rena-plugin-spi/Cargo.toml) | GVR 动态路由、Fail-Closed ACL、统一 `/mcp` 与纯轻量化 `PluginRegistry` | `rena-plugin-spi` 零内部/异步依赖 |
| **L6 扩展与组合根** | [rena-plugin-lo](../../crates/rena-plugin-lo/Cargo.toml) / [rena-world-api](../../crates/rena-world-api/Cargo.toml) | `CausalBranchesPlugin`（`causal/v1/branches` · 绑定 `DatasetRegistry`）、`WorldEngine`、`CausalEpisodeSession` | 扩展与核倒置解耦 |
| **L5b 渐进编译器** | [rena-world-compiler](../../crates/rena-world-compiler/Cargo.toml) | `compile_narrative_world`、`compile_narrative_mutation`、`compile_isomorphic_draft`、`anonymize_draft`、`load_and_verify_private_mount` | 仅依赖 `rena-world-spi`，无横向插件耦合 |
| **L5b 策略与对齐** | [rena-world-policy](../../crates/rena-world-policy/Cargo.toml) | `UtilityLookaheadPolicy`、`RuleBaselinePolicy`、`PointwiseCalibratedPolicy`、`SafeTlsLlmPolicy` | 纯单候选无序特征 + 签名排序；TLS 1.3 leaf pin + 清零 |
| **L5b 混合规划器** | [rena-world-planner](../../crates/rena-world-planner/Cargo.toml) | `BeamHybridPlanner`（状态去重搜路径）、`BottleneckCore`（软锁/不可达归因）、`TippingPoint` | Scratch 分支无污染前瞻搜证 |
| **L5b 认知引擎** | [rena-world-epistemic](../../crates/rena-world-epistemic/Cargo.toml) | `DefaultEpistemicEngine`、`DefaultActionGrounder`（Belnap `Truth4` 非干涉投影 + `NumericDomainSpec` 动态实例化） | 对每个演员彻底剥离 `cog:worldTruth` |
| **L5b 动力学求解** | [rena-dynamics-ode](../../crates/rena-dynamics-ode/Cargo.toml) | `Rk4HybridDynamicsKernel`（开放量纲代数、`if_else`/`step` 分段函数 + 本体拓扑升维 Flow + 零穿越检测） | 支持任意 `a*b/(c*d)` 复合单位校验 |
| **L5b 存储适配器** | [rena-world-store-rdf](../../crates/rena-world-store-rdf/Cargo.toml) / [rena-world-store-mem](../../crates/rena-world-store-mem/Cargo.toml) | `RdfWorldStore<DiskDataset/MemoryDataset>`（命名图持久化与原生 SPARQL）与 CoW `MemoryWorldStore` | 原生 RDF 四元组存储，零整库 JSON Blob |
| **L5a 纯核与 SPI** | [rena-world-spi](../../crates/rena-world-spi/Cargo.toml) / [rena-world-kernel](../../crates/rena-world-kernel/Cargo.toml) | 7 项核心 Trait、`NumericDomainSpec`、`MechanismPatch` 与无状态编排核 | `SPI` 仅依赖 `rena-rdf` + `rena-plugin-spi`；`Kernel` 严格依赖倒置 |

> 架构详情与门禁规则见 [统一 API 与 MCP 网关标准](../02-design/api/rena-api-standard.md) 与 [Rena 插件架构与注册协议标准](../02-design/rena-plugin-standard.md)。

---

## 三、核心能力与内部 Rust SDK 接入示例（可选）

> 以下接口均以 [lib.rs](../../crates/rena-world-api/src/lib.rs)、[facade.rs](../../crates/rena-world-api/src/facade.rs)、[episode_session.rs](../../crates/rena-world-api/src/episode_session.rs) 与 [tenant_acl.rs](../../crates/rena-world-api/src/tenant_acl.rs) 当前源码为准。

### 1. 初始化原生 RDF 引擎、推进连续动力学并执行原生 SPARQL 查询

```rust
use rena_world_api::spi::{
    state_graph_iri, events_graph_iri, IntegrationBudget, MechanismBundle,
};
use rena_world_api::WorldEngine;

fn run_rdf_engine(ttl_bytes: &[u8], bundle: MechanismBundle, disk_dir: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    // 也可选 WorldEngine::open_rdf_memory() 或极速纯内存 WorldEngine::open_memory()
    let engine = WorldEngine::open_rdf_disk(disk_dir)?;
    let world = "w-prod".to_string();
    let branch = "main".to_string();
    engine.init_branch_from_turtle(&world, &branch, ttl_bytes, Some(bundle))?;

    // 基于分支隔离执行多步预演或分叉实验，不影响主分支 head
    engine.fork_branch(&world, &branch, &"whatif".into())?;

    // 推进连续 ODE + 混合阈值零穿越检测，提交为原子 RDF 四元组与事件链
    let summary = engine.advance_time(&world, &"whatif".into(), 6.0, &IntegrationBudget::default(), "op-adv-1")?;
    println!("final_time={}, triggered={}", summary.final_time, summary.triggered.len());

    // 原生 SPARQL 1.2 查回实时物理量与提交事件图
    let sg = state_graph_iri(&world, "whatif");
    let eg = events_graph_iri(&world, "whatif");
    let _rows = engine.query_sparql(&format!(
        "SELECT ?s ?p ?o WHERE {{ GRAPH <{sg}> {{ ?s ?p ?o }} }} LIMIT 20"
    ))?;
    let _ev_rows = engine.query_sparql(&format!(
        "SELECT ?kind WHERE {{ GRAPH <{eg}> {{ ?e a <urn:rena:world-vocab:CommittedEvent> ; <urn:rena:world-vocab:eventKind> ?kind . }} }}"
    ))?;
    Ok(())
}
```

### 2. 多轮通用因果会话、反事实破局搜索与一致性审计（`CausalEpisodeSession`）

`CausalEpisodeSession` 为上层消费方提供领域无关的“多轮预演 → 原子提交 → 一致性审计”标准闭环，既可从 RDF Turtle 直接引导（`bootstrap_from_turtle`），也可从声明式 JSON 草案渐进编译（`bootstrap_from_draft`）：

```rust
use rena_world_api::spi::{GoalSpec, PlanSearchResult, SearchBudget};
use rena_world_api::{CausalEpisodeSession, PointwiseCalibratedPolicy, WorldEngine};

fn rehearse_and_audit(ttl: &[u8], bundle: rena_world_api::spi::MechanismBundle) -> Result<(), Box<dyn std::error::Error>> {
    let engine = WorldEngine::open_rdf_memory();
    let session = CausalEpisodeSession::bootstrap_from_turtle(
        engine, "w-ops", "main", ttl, bundle, "urn:example:ops:", "ops",
    )?;

    // 1. 视角隔离 + 前瞻预演 + 多步破局搜证（只读 Scratch，不改主库）
    let report = session.rehearse_turn(
        "ops:PlannerOps",
        8.0,
        &PointwiseCalibratedPolicy::default(),
        Some(&GoalSpec {
            target_expression: "ops:RegionalHub.inventory >= 50.0".into(),
            horizon: 8.0,
        }),
    )?;
    if let Some(PlanSearchResult::Unreachable(core)) = report.planner_result {
        println!("blocked bottleneck: {} ({:?})", core.reason, core.blocked_rules);
    }

    // 2. 外部模型/Agent 提案提交前的一致性审计（阻断未授权信息泄露、负库存幻觉与数值矛盾）
    let audit = session.audit_draft(
        "ops:PlannerOps",
        &[("ops:RegionalHub", "inventory", 100.0)],
        &[],
        &[("ops:RegionalHub", "inventory", 0.0, 1000.0)],
    )?;
    assert!(audit.consistent, "violations: {:?}", audit);
    Ok(())
}
```

### 3. Tier-2 动态机制补丁三段隔离验证与多租户 HMAC 准入

- **机制补丁沙箱（`validate_patch` / `promote_patch`）**：支持在运行时提交新增连续流、阈值或动作 `MechanismPatch`。内核在独立 Scratch 上依次校验「静态量纲与 Schema 封闭性 → `standard_dt` / `stress_dt` 极端步长稳定性 → 消费方不变量回归与轨迹差分」，未通过补丁零写入主干。
- **多租户来源 ACL 钩子（`TenantSourceAclHook`）**：通过 `issue_binding`、`issue_grant` 与 `set_principal` 对每一次 `StepContext` 执行恒定时间 HMAC-SHA256 验签、作用域/图前缀限制与不可复活吊销（`revoke_grant`）。
- **外部大模型受控策略（`SafeTlsLlmPolicy`）**：默认关闭外发、强制 TLS 1.3 + 可选证书 leaf SHA-256 钉选、构造与析构自动清零请求凭据字节、拒绝重排篡改与白名单外幻觉动作、未知计费保留 `cost_usd = None`。
- **渐进编译与安全本地挂载（`compile_isomorphic_draft` / `load_and_verify_private_mount`）**：支持受版权保护或涉密语料通过环境隔离目录与小写 64 位 SHA-256 清单核验挂载（阻断 `..` 路径穿越与篡改），并提供双射同构脱敏镜像（`anonymize_draft`）。

---

## 四、独立验证测试集与四大文字叙事端到端实测

Rena 使用自有 5 域核心基准与 3 套声明式文字叙事场景基准（[world-benchmarks-v1](../../tests/fixtures/world-benchmarks-v1/README.md)）及零 Mock 真实 `rena serve` 黑盒 E2E（[lo_v1_apiserver_e2e.rs](../../crates/rena/tests/lo_v1_apiserver_e2e.rs) / [lo_l2_benchmark_a_supply_chain_e2e.rs](../../crates/rena/tests/lo_l2_benchmark_a_supply_chain_e2e.rs)）完成端到端验证：

| 验证场景 / 域 | 验证能力重点 | 本地复现命令 |
| --- | --- | --- |
| **四大文字叙事统一服务端实测** | 真实启动 `rena serve` + HTTP `/v1/api/causal/v1` + `rmcp` `/mcp`：小说跨章演进/白谎审计、剧本杀私聊与 `Truth4::Conflict` 查证、密室合成/倒计时与 `BottleneckCore` 软锁定位、游戏多线结局与存档冷重启 | `cargo test --offline -p rena --test unified_apiserver_e2e --test narrative_four_genres_e2e` |
| **域 1：古典供应链断粮（`guandu-supply-v1`）** | 变结构本体 ODE 重配、精确危机相变、四值认知隔离与 4 臂（含独立 `#[ignore]` 在线 LLM）对照 | `cargo test --offline -p rena-world-kernel --test guandu_m1_e2e`<br>`cargo test --offline -p rena-world-api --test m2_benchmarks_e2e` |
| **域 2：耦合规则谜题（`archive-variants-v1`）** | 7 变体耦合 ODE 多角色搜索（5 可行全解、不可达瓶颈核）与 100% 顺序不变性 | `cargo test --offline -p rena-world-planner --test planner_tests` |
| **域 3：渐进编译与白谎对照（`jueqinggu-epistemic-v1`）** | L0→L2 渐进形式化、SHA-256 安全挂载、白谎翻转非干涉与 `PointwiseCalibratedPolicy` 校准 | `cargo test --offline -p rena-world-compiler`<br>`cargo test --offline -p rena-world-api --test m3_jueqinggu_e2e` |
| **域 4：数据中心冷却热控（`datacenter-thermal-v1`）** | 复合量纲代数、`Truth4::Conflict` 传感器冲突、热宕机故障重切、`open_rdf_disk` 重开查回与 Tier-2 补丁验证 | `cargo test --offline -p rena-world-api --test platform_benchmark_suite` |
| **域 5：多级供应链断航（`supply-chain-bullwhip-v1`）** | 双边动态图流、`StockoutCrisis` 临界断货、`BottleneckCore` 航空许可瓶颈与 HMAC 多租户 ACL | `cargo test --offline -p rena-world-api --test platform_benchmark_suite` |

一键架构防膨胀与全套基准预检：

```powershell
node tests/fixtures/world-benchmarks-v1/validate.mjs
node scripts/harness/world-arch-check.mjs
node --test tests/harness/world-arch-check.test.mjs
cargo check --workspace --offline
cargo clippy --offline -p rena-world-spi -p rena-world-kernel -p rena-dynamics-ode -p rena-world-epistemic -p rena-world-store-mem -p rena-world-store-rdf -p rena-world-planner -p rena-world-policy -p rena-world-compiler -p rena-world-api -p rena-plugin-causal -p rena --all-targets -- -D warnings
cargo test --offline -p rena-world-spi -p rena-world-kernel -p rena-dynamics-ode -p rena-world-epistemic -p rena-world-store-mem -p rena-world-store-rdf -p rena-world-planner -p rena-world-policy -p rena-world-compiler -p rena-world-api -p rena-plugin-causal
cargo test --offline -p rena --test unified_apiserver_e2e --test narrative_four_genres_e2e
```

---

## 五、外部消费方联调约定

1. **单向集成原则**：上层消费方按本指南封装领域本体与动作 Schema，主动调用 `rena-world-api` 或本仓发布的标准接口与容器入口（`v0.10.5` 已同步合入 `#140`，在 `plan` / `BeamHybridPlanner` 规划搜索前通过 `ActorDiscoveryContext` 四级推导主体并在零匹配时 Fail-Closed 返回 `400 INVALID_SCHEMA: NoDiscoverableActor: ...`）；Rena 内核与基准集保持纯技术中立，不耦合具体业务 UI 或业务仓生命周期。
2. **历史 HTTP 因果原型**：旧 `crates/rena-causal*`（原实验性单步 HTTP 原型）已冻结并归档于只读 Tag `archive/legacy-causal-710k-20261123`，新接入请直接使用本文档描述的 **ON-HDS v2（`v0.10.5`）** 架构能力，并推荐统一迁往活态本体 `/v1/datasets/{dataset}/lo/*`（详见 [API 与 MCP 网关参考](api-reference.md)）。
