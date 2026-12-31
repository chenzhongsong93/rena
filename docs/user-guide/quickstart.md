# Quick Start · 10 分钟跑通 rena（v0.12.0）

> **真源指针**：CLI 参数与语义 SSOT = `crates/rena/src/main.rs` + [配置参考](configuration.md) + [统一 API 与 MCP 网关标准](../02-design/api/rena-api-standard.md) + [HTTP API 与 MCP 参考](api-reference.md)。

**rena（`v0.12.0`）** 是用 Rust 原生构建的领域无关知识图谱数据库与通用活态本体（Living Ontology L2）及世界因果决策平台：单个二进制 **`rena`** 同时承载自研统一 GVR API/MCP 网关（主推荐单 `v1` 快捷入口 `/v1/datasets/{dataset}/{group}/*`）、**ON-HDS v2 + Living Ontology L2 统一演化底座**，以及可按需卸载的 **Apache Jena / Fuseki 协议兼容层**。

本指南带你在 10 分钟内跑通：启动 `rena` → 探测 `/v1/*` 统一网关、创建 `/v1/datasets` 数据集与 ON-HDS 因果分支 → 调用统一 `/mcp` → 装载 RDF 数据、执行 SPARQL 与时态推理 → 访问 `/ui` Web 控制台与 `/export` 物理快照出口。

---

## 前置条件

- **源码运行（推荐）**：Rust 工具链（建议 Rust 1.85+，仓内 CI 基线为 Rust 1.96）；
- **容器运行（可选）**：Docker，使用仓内 [`infra/docker/Dockerfile`](../../infra/docker/Dockerfile) 构建本地镜像；
- **`curl`**：Windows 用户可在 PowerShell / Git Bash 下使用同形命令。

---

## 第一步：启动统一服务端 `rena`

### 方式 A：从源码构建启动

```bash
# 1) 编译统一服务端二进制 `rena`
cargo build --release -p rena

# 2) 验证版本输出（应输出 rena 0.12.0）
./target/release/rena --version

# 可选：一键初始化 Zero-IRI 世界示例目录（narrative | supply-chain）
./target/release/rena init narrative --dir ./demo-world

# 3) 启动服务（默认同时挂载 `rena.causal.branches` 与 `rena.compat.fuseki`）
./target/release/rena serve --storage disk --dir ./rena-data --port 3030

# 若仅需纯统一网关 + MCP、关闭 Fuseki 兼容端点，可追加 `--compat-fuseki=false`
```

### 方式 B：使用仓内 Dockerfile 构建并启动容器

```bash
# 1) 构建本地容器镜像（也可直接拉取 quay.io/xingdongweitu/rena:0.12.0）
docker build -f infra/docker/Dockerfile -t quay.io/xingdongweitu/rena:0.12.0 .

# 2) 启动持久化容器（容器内固定监听 3045，映射到宿主 3030）
docker run -d --name rena \
  -p 3030:3045 \
  -v rena-data:/data \
  quay.io/xingdongweitu/rena:0.12.0 \
  serve --storage disk --dir /data --port 3045

# 3) 验活（统一网关与兼容探活均在线）
curl -s http://localhost:3030/v1/health
curl -s http://localhost:3030/$/health
```

> 说明：
> - `--storage disk` + `--dir` 选择**落盘引擎**（`rena-disk`，`fmt v8`，数据持久化）；本地快速试用也可用 `--storage memory`（`rena-mem`，重启数据即失）。
> - 容器默认入口为 `rena`，暴露端口 `3045`，数据卷挂载目录为 `/data`。

---

## 第二步：体验统一网关（`/v1/*`）、ON-HDS 因果空间与 `/mcp`

### 1. 插件与 API 组发现

```bash
# 查看已加载的 `rena-plugin/1` 插件（可见 Capability / Extension / Compat 分类）
curl -s http://localhost:3030/v1/plugins

# 获取动态 OpenAPI 3.1.0 规范文档与已挂载的 GVR API 组
curl -s http://localhost:3030/v1/openapi.json
curl -s http://localhost:3030/v1/api
curl -s http://localhost:3030/v1/api/causal/v1
```

### 2. 创建 `/v1/datasets` 数据集与 ON-HDS 因果分支

```bash
# 通过统一网关创建一个持久化数据集（与 Fuseki 兼容端点共享同一 DatasetRegistry）
curl -s -X POST http://localhost:3030/v1/datasets \
  -H "Content-Type: application/json" \
  -d '{"name":"hello-world"}'

# 在 Dataset "hello-world" 上初始化主分支（省略 /datasets/{dataset} 前缀则指向已注册 default 库）
curl -s -X POST http://localhost:3030/v1/api/causal/v1/datasets/hello-world/branches \
  -H "Content-Type: application/json" \
  -d '{"branch":"main","turtle":""}'

# 列举分支与查看主分支状态
curl -s http://localhost:3030/v1/api/causal/v1/datasets/hello-world/branches
curl -s http://localhost:3030/v1/api/causal/v1/datasets/hello-world/branches/main
```

> 完整的叙事世界声明（`rena-narrative-world/1`）、角色四值认知非干涉、反事实重演（`rehearse`）与规划（`plan`）闭环实操，见 [ON-HDS 世界因果引擎指南](world-causal-engine.md)。

### 3. 通过进程级 Streamable HTTP `/mcp` 调用同源工具

```bash
# 发送 MCP initialize 握手请求（Streamable HTTP 规范要求 Accept 同时包含 json 与 event-stream）
curl -i -X POST http://localhost:3030/mcp \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"quickstart","version":"0.12.0"}}}'
```

从响应头获取 `Mcp-Session-Id`，即可携带该会话头调用 `tools/list` 查看统一网关暴露的 **7 枚 `world_*` 黄金 MCP 原语**（`world_dataset` + `world_context` / `world_stage` / `world_rehearse` / `world_commit` / `world_plan` / `world_timeline`）与默认挂载 `rena.lo` 的 **14 枚 `lo_*` 活态本体工具**（注：`world_dataset` 需 `author`/`admin` 档位，未开启认证时默认放行 `admin`，开启认证后默认 Fail-Closed 收紧至 `agent`，可通过 `--auth-principal`、`--auth-markings` 与 `X-Rena-MCP-Profile` 控制）。完整接入流程见 [MCP 接入教程](howto/mcp-integration.md)。

---

## 第三步：装载 RDF 数据与运行 SPARQL 查询

> 若启动时未传 `--compat-fuseki=false`，`rena.compat.fuseki` 兼容层默认在线。

### 装载一段 Turtle（GSP 写入）

把下面 4 行存为 `demo.ttl`：

```turtle
@prefix ex: <http://example.org/> .
ex:alice ex:knows ex:bob, ex:carol .
ex:bob ex:knows ex:dave .
```

通过 GSP（Graph Store Protocol）端点 POST 到默认图：

```bash
curl -X POST "http://localhost:3030/dataset/default/data?default" \
  -H "Content-Type: text/turtle" \
  --data-binary @demo.ttl
# 期望：HTTP 200（写入 3 个三元组）
```

> GSP 端点四动词（GET/POST/PUT/DELETE）均可用；POST 追加、PUT 整图替换；`?default` 指默认图，`?graph={uri}` 指定命名图。Content-Type 支持 Turtle/N-Triples/TriG/N-Quads/JSON-LD/RDF-XML/RDFa 七种格式。

### 查询（SPARQL SELECT & Property Path）

```bash
curl -X POST http://localhost:3030/dataset/default/sparql \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'SELECT ?s ?o WHERE { ?s <http://example.org/knows> ?o } ORDER BY ?s ?o'
```

试试 Property Path（传递闭包）：

```bash
curl -X POST http://localhost:3030/dataset/default/sparql \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'SELECT ?o WHERE { <http://example.org/alice> <http://example.org/knows>+ ?o }'
# alice 认识的人、以及他们认识的人：bob / carol / dave
```

结果格式跟随 `Accept` 头协商（SPARQL 结果：JSON/XML/CSV/TSV；CONSTRUCT 等 RDF 出口：Turtle/N-Triples/RDF-XML/JSON-LD/TriG/N-Quads）：

```bash
curl -H "Accept: text/csv" -X POST http://localhost:3030/dataset/default/sparql \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }'
```

### 进阶：时态查询（Event Calculus）

装载一段带时间的事件——「alice 在 t=100 进入大厅，t=250 离开」：

```bash
curl -X PUT "http://localhost:3030/dataset/default/data?graph=http://example.org/events" \
  -H "Content-Type: text/turtle" \
  --data-binary 'PREFIX ec: <https://rena.dev/ec#>
PREFIX : <http://example.org/>
:e1 ec:happensAt 100 ;
    ec:initiates [ ec:fluentOf :alice ; ec:prop :locatedIn ; ec:value :hall ] .
:e2 ec:happensAt 250 ;
    ec:terminates [ ec:fluentOf :alice ; ec:prop :locatedIn ; ec:value :hall ] .'
```

问「t=200 时 alice 在大厅吗」——`rena:holdsAt` 直接判定：

```bash
curl -X POST http://localhost:3030/dataset/default/sparql \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?who WHERE {
  FILTER(rena:holdsAt(?who, <http://example.org/locatedIn>, <http://example.org/hall>, 200))
  BIND(<http://example.org/alice> AS ?who) }'
# → alice（区间 [100,250) 内成立；把 200 换成 300 则零行）
```

区间全貌走专用端点：`curl -s 'http://localhost:3030/dataset/default/ec/intervals'`。事件/时态建模与自演化置信度查询详见 [API 参考 §2A](./api-reference)。

---

## 第四步：Web 控制台与物理快照导出

浏览器打开 **http://localhost:3030/ui/#panel=workbench**——内置八个面板（含活态本体工作台 & Proposal Inbox）：

| 面板 | 一句话 |
|------|--------|
| Workbench | 活态本体工作台（分支管理、`Proposal Inbox` 8 态审校、三视角画布与 OpenAPI 3.1 自检） |
| Dashboard | 服务与数据集总览 |
| Query | 浏览器里直接写 SPARQL 并查看结果 |
| Explore | 图数据浏览探索 |
| SHACL | 在线提交 SHACL 校验 |
| Data | GSP 数据查看与管理 |
| Datasets | 数据集（库）管理 |
| Health | 健康状态与指标 |

控制台零外链、零额外依赖，随 `rena` 内置。对于新建的 `fmt v8` 数据集，还可使用物理快照完整导出：

```bash
curl --fail-with-body -H 'Accept: application/json' http://127.0.0.1:3030/dataset/default/export
```

> 注意：如从早期 `v4` / `v5` / `v6` / `v7` 旧数据目录升级，须先执行 `rena migrate --from <旧目录> --to <新目录>` 离线复制升级，详见 [CLI 参考](cli-reference.md) 与 [物理 dataset 传输与迁移](howto/physical-dataset-transport.md)。

### 收尾：停止与清理容器

```bash
docker stop rena && docker rm rena        # 停止并移除容器
docker volume rm rena-data                # （可选）连数据一起删
```

---

## 下一步

- **ON-HDS 世界因果引擎**：状态演化、四值认知、规划与叙事推演 → [world-causal-engine.md](world-causal-engine.md)
- **插件开发与控制**：`rena-plugin/1` 与 `--compat-fuseki` → [howto/plugin-development.md](howto/plugin-development.md)
- **部署指南**：多场景矩阵（纯统一网关 / 本地试用 / 单机生产 / 安全面 / 集群 HA / Fuseki 迁移）→ [deployment.md](deployment.md)
- **配置与 CLI**：全部 7 个子命令（含 `bulk-load`）与 69 项 `serve` 参数 → [cli-reference.md](cli-reference.md) · [configuration.md](configuration.md)
- **运维手册**：备份、指标、故障排查与 `fmt v8` 存储升级 → [operations.md](operations.md)
