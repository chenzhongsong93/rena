# 部署指南（v0.12.0）

> **容器镜像构建说明**：体验完整 **`v0.12.0`** 能力（**Living Ontology L2 统一演化内核**、Mandatory Marking / RLS、`rena-explorer/1` 瓶颈割集与持久稀疏账本、`D2-B` 净身 `rmeta.ttl` v2 `36` 词项、单 `v1` 快捷入口 `/v1/datasets/{dataset}/{group}/*`、OpenAPI 3.1.0、进程级 `/mcp`、`fmt v8` 冷热分层存储与并发块缓存、亿级 `bulk-load v8` 冲刺、`--memory-budget-mb` 统一预算控制器、Linux `tikv-jemallocator` / Windows `mimalloc` 及 W3C 1.1/1.2 + SRL 1.2 全量兼容），可使用仓内 [`infra/docker/Dockerfile`](../../infra/docker/Dockerfile) 构建本地镜像 `quay.io/xingdongweitu/rena:0.12.0`（`docker build -f infra/docker/Dockerfile -t quay.io/xingdongweitu/rena:0.12.0 .`），或从源码构建二进制 `rena`（`cargo build --release -p rena`）。

> **真源指针**：CLI 参数与语义 SSOT = `crates/rena/src/main.rs` + [配置参考](configuration.md) + [统一 API 与 MCP 网关标准](../02-design/api/rena-api-standard.md) + [HTTP API 与 MCP 参考](api-reference.md)。

rena 以单二进制 / 单容器单进程形态交付：统一服务端可执行文件固定命名为 **`rena`**（容器入口 `ENTRYPOINT ["rena"]`），端口 `EXPOSE 3045`，缺省命令 `serve --storage disk --dir /data --port 3045`。构建默认启用 `kafka` feature。

## 场景矩阵

| 场景 | 推荐形态 | 一句话 |
|------|----------|--------|
| 本地试用 | Docker (`quay.io/xingdongweitu/rena:0.12.0`) · `--storage memory`（`rena-mem`） | 一条命令起服务，零配置，重启数据即失 |
| 单机生产 | Docker (`quay.io/xingdongweitu/rena:0.12.0`) · `--storage disk`（`rena-disk`）+ 挂卷 + `--auth` | 数据持久化（`fmt v8`）+ Basic 认证，最小生产形态 |
| 带安全面生产 | disk + `--auth-file`（argon2id）+ `--acl-file` + `--rate-limit` + TLS | 凭证不落明文、按库授权、限流与加密齐全 |
| 高可用生产 | 3 节点集群 · disk + `--cluster-init` | 机器故障零停机——少数派节点故障服务可用、已提交写零丢失 |
| 嵌入式 | WASM SDK（`rena-wasm` crate） | 浏览器 / Node 内嵌 RDF 查询引擎（`npm` 发布流就绪前通过源码构建 `pkg`） |
| 从 Fuseki 迁移 | `rena.compat.fuseki` 默认挂载直连 | SPARQL/GSP 端点协议兼容，客户端只需改 baseURL；`/dataset/{ds}/mcp` 与 `/scenario*` 已返回迁移头 |
| **纯统一网关与插件裁剪** | `rena serve` + `--compat-fuseki=false` / `--disable-plugin` | 卸载 Fuseki 兼容端点或特定插件，仅暴露 `/v1/*` + `/mcp` |

---

## 场景一：本地试用（内存引擎）

```bash
# 先构建本地镜像（若已从源码构建，也可直接执行 ./target/release/rena serve）
docker build -f infra/docker/Dockerfile -t quay.io/xingdongweitu/rena:0.12.0 .

docker run -d --name rena -p 3030:3045 \
  quay.io/xingdongweitu/rena:0.12.0 \
  serve --storage memory --port 3045

curl http://localhost:3030/v1/health   # 统一网关健康检查
curl http://localhost:3030/$/health    # Fuseki 兼容探活：{"status":"ok"}
```

- 内存引擎（`rena-mem`）：装载与查询全内存，性能最好，重启数据即失；
- 也可挂 `--load /path/to/seed.ttl`（容器内路径，配合 `-v` 挂载）实现启动即播种。

## 场景二：单机生产（落盘引擎 + 挂卷 + auth）

`docker run` 形态：

```bash
docker run -d --name rena \
  -p 3030:3045 \
  -v rena-data:/data \
  quay.io/xingdongweitu/rena:0.12.0 \
  serve --storage disk --dir /data --port 3045 \
  --auth admin:'你的强密码'
```

`docker-compose` 示例形态：

```yaml
services:
  rena:
    image: quay.io/xingdongweitu/rena:0.12.0
    build:
      context: .
      dockerfile: infra/docker/Dockerfile
    container_name: rena
    ports:
      - "3030:3045"              # 宿主:容器（容器内固定 3045）
    command:
      - serve
      - --storage
      - disk
      - --dir
      - /data
      - --port
      - "3045"
      - --auth                    # 生产凭据经 env 注入（勿硬编码进 git）
      - ${RENA_AUTH_USER_PASS}    # 形态 USER:PASS
      - --dataset-name
      - default                   # 预置主库注册名（可按业务命名）
      - --union-default-graph-dynamic   # 动态建库默认开 union（按需）
    volumes:
      - rena-data:/data
    healthcheck:
      test: ["CMD", "curl", "-sf", "http://127.0.0.1:3045/v1/health"]
      interval: 10s
      timeout: 3s
      retries: 5
      start_period: 15s
    restart: unless-stopped

volumes:
  rena-data:
```

要点：

- `--auth` 可重复传多组 `USER:PASS`；启用后除探活端点（`/v1/health`、`/$/health`、`/$/ping`、`/dataset/$/ping`）外均受认证保护（RFC 7617 Basic 认证）；
- 动态建库：`POST /v1/datasets`（JSON `{"name":"X","dbType":"rena-disk"}`，统一网关主入口；兼容层 `POST /$/datasets?dbName=X&dbType=rena-disk` 共用同一 `DatasetRegistry`）——白名单名 `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`；单进程单引擎，`dbType` 必须与进程引擎匹配；
- `--max-datasets N` 可选配额上限（含静态库计数，超限 429）。

## 场景三：带安全面生产（auth-file + ACL + TLS + 限流）

```yaml
services:
  rena:
    image: quay.io/xingdongweitu/rena:0.12.0
    container_name: rena
    ports:
      - "3045:3045"
    command:
      - serve
      - --storage
      - disk
      - --dir
      - /data
      - --port
      - "3045"
      - --auth-file
      - /etc/rena/auth.txt          # argon2id PHC 哈希，支持 2/3/4/5 段（[tenant:]user:hash[:principal[:on_behalf_of]]）
      - --acl-file
      - /etc/rena/acl.txt           # 每行 [tenant:]user=datasets,r|rw|rwa，未匹配 = 拒（fail-closed）
      - --rate-limit
      - "600"                       # 每 key 每分钟 600 次，超限 429 + Retry-After
      - --rate-limit-burst
      - "50"                        # 任意 1 秒内至多 50 次
      - --tls-cert
      - /etc/rena/tls/cert.pem      # 与 --tls-key 成对给出后 HTTPS 直听（rustls/ring，无 C 链）
      - --tls-key
      - /etc/rena/tls/key.pem
    volumes:
      - rena-data:/data
      - ./auth.txt:/etc/rena/auth.txt:ro
      - ./acl.txt:/etc/rena/acl.txt:ro
      - ./tls:/etc/rena/tls:ro
    restart: unless-stopped
```

说明：

- **`--auth-file`（推荐生产面）**：argon2id PHC 串哈希，未知用户等时哨兵防枚举；`--auth` 明文形态仅建议开发/试用；
- **`--acl-file`**：per-dataset 三档权限（r 只读 / rw 读写 / rwa 读写+管理），`*` 双侧通配；须与认证面同启，否则启动期报错；
- **限流**：双层键控——认证用户（租户:用户）优先，未认证请求按客户端 IP（401 前的爆破面同样被限）；探活端点豁免；
- **TLS**：直接 HTTPS 监听；若 TLS 终止于反向代理（nginx/网关），则不传本组参数即可。

## 场景四：嵌入式（WASM SDK）

rena 的核心 RDF 查询能力可编译为 `wasm32-unknown-unknown`（`rena-wasm` crate）：装载七格式 RDF 数据 + SELECT/ASK/CONSTRUCT 查询 + 六种结果出口，全进程内运行、零服务端依赖，适合浏览器端或 Node 端内嵌。

```js
const { query } = require("@rena/engine");
const result = query(turtleData, "SELECT ?s ?o WHERE { ?s ?p ?o }", "json");
```

> 从源码用 `wasm-bindgen` 编译生成本地 `pkg` 目录的完整步骤见 [嵌入式 SDK 教程](howto/embedded-sdk.md)（npm 官方源正式上线前按源码构建路径集成）。体积两档：`full` ~2.2MB / `slim` ~1.5MB。

## 场景五：从 Fuseki 迁移

rena 通过内置 `Compat` 插件 `rena.compat.fuseki`（默认启用，`--compat-fuseki=true`）兼容 Fuseki 的 HTTP 协议面，标准客户端（Jena ARQ、rdflib、SPARQL 客户端库等）改 baseURL 即可直连：

| Fuseki | rena | 说明 |
|--------|------|------|
| `GET/POST {base}/{ds}/sparql` | `GET/POST {base}/dataset/{ds}/sparql` | SPARQL 查询（协议同形，经客户端 baseURL 含路径段口径对接） |
| `{base}/{ds}/update` | `{base}/dataset/{ds}/update` | SPARQL 更新 |
| `{base}/{ds}/data` | `{base}/dataset/{ds}/data` | GSP 四动词 |
| `{base}/{ds}/shacl` | `{base}/dataset/{ds}/shacl` | SHACL 校验 |
| `/$/ping` `/$/health` `/$/metrics` | 同名 | 探活/指标（另有统一网关 `/v1/health`） |

迁移步骤：

```bash
# 1) Fuseki 侧逐图 dump
curl -u user:pass "http://fuseki:3030/{ds}/data?graph={uri}" \
  -H "Accept: text/turtle" > dump.ttl

# 2) rena 侧整图 PUT（同图名）
curl -u user:pass -X PUT "http://rena:3045/dataset/{ds}/data?graph={uri}" \
  -H "Content-Type: text/turtle" --data-binary @dump.ttl

# 3) 对拍：双侧 COUNT / 关键查询差分
```

**迁移注意（breaking）**：

- 动态建库 `POST /$/datasets` 的 `dbType` 取值**不使用** Fuseki 的 `mem`/`tdb2`，而是 rena 自有引擎名 `rena-mem`/`rena-disk`——旧值直接 400 拒收（无兼容别名）；
- rena 首个 dataset 缺省注册名 `default`，可用 `--dataset-name` 对齐客户端期望名（如 `app-{project_id}`）；
- `/update` 端点的 `LOAD <file:...>` 本地文件装载默认拒绝（安全默认），需配 `--load-root <PATH>`（可重复）白名单后恢复；
- GSP 命名图新建返回 201、已存在 200（对齐 Fuseki 语义）。

## 场景六：集群高可用部署

**解决什么**：单机 + 挂卷形态下，一台机器故障 = 服务中断（恢复靠 WAL 重启或备份回灌）。集群模式把**机器故障面**收敛为「少数派节点故障」：3 节点部署时任一节点宕机，服务继续可用且已提交写零丢失（CP 语义——一致性优先）。

适合与不适合：

- **适合**：已上生产的单机形态升级——要消除「单点故障即停机」窗口时；对写丢失零容忍的关键数据；
- **与单机 + 定期备份互补**：备份解决误删/灾难回滚（RPO = 备份间隔），集群解决机器故障可用性（RPO = 0，已提交不丢）——两者可并用；
- **不适合当扩展方案**：当前为高可用复制而非分片——3 节点存同一份数据，不提升容量与写吞吐上限。

### 快速上手（3 节点）

compose 编排见 `infra/docker/cluster-compose.yml`（三节点 rena1/rena2/rena3 + 独立集群网段 + 共享 secret）。每节点命令形态摘编：

```bash
# 节点 1（主机名 n1）
rena serve --storage disk --dir /data \
  --cluster-init "1,2,3" --cluster-node-id 1 \
  --cluster-peer 2=http://n2:3030 --cluster-peer 3=http://n3:3030 \
  --cluster-secret "$CLUSTER_SECRET"

# 节点 2（主机名 n2）——仅 node-id 与 peer 视角不同
rena serve --storage disk --dir /data \
  --cluster-init "1,2,3" --cluster-node-id 2 \
  --cluster-peer 1=http://n1:3030 --cluster-peer 3=http://n3:3030 \
  --cluster-secret "$CLUSTER_SECRET"

# 节点 3 同理（--cluster-node-id 3，peer 列 1、2）
```

| 参数 | 语义 |
|------|------|
| `--cluster-init <IDS>` | 初始成员表（逗号分隔节点号，如 `"1,2,3"`，**全节点同参**）。给出即启用集群模式；须配 `--storage disk` + `--dir <PATH>`（运行期校验，缺失启动报错） |
| `--cluster-node-id <N>` | 本节点号（必须在自己的 `--cluster-init` 成员表内，否则启动报错） |
| `--cluster-peer <N=ADDR>` | 对端地址（**可重复**；形态 `N=http://host:port`；自身 id 的条目被忽略） |
| `--cluster-secret <S>` | 集群内部共享密钥（内部消息端点 `X-Cluster-Secret` 头校验；全节点一致；即便配了 secret 仍建议集群网段隔离） |

完整参数语义见 [configuration.md](configuration.md)「集群高可用」节。

### 读写语义

- **每 dataset 一个 Raft 组**，全部 dataset 参与复制；
- **写必须发 leader**（SPARQL Update / GSP 写动词 / bulk-insert 等）：写经 leader 复制到多数派，应答点 = leader 本节点 apply 完成——leader 内读写线性一致；
- **非 leader 写**：返回明确错误 `NotLeader: 本节点 n2 非 leader（hint: n1）——写请求请发往 leader`——客户端按 hint 重定向重试，或前置负载均衡把写固定路由到当前 leader；
- **读 = 本地已 apply 快照**：任意节点可读；follower eventual（按本节点 apply 进度追平，窗口内可能读到略旧数据）。

### 观测：`GET /$/cluster/status`

```bash
curl -s http://n1:3030/$/cluster/status
```

```json
{
  "nodeId": 1,
  "selfAddr": "http://n1:3030",
  "voters": [1, 2, 3],
  "runningGroups": 1,
  "groups": [
    { "dataset": "default", "role": "leader", "isLeader": true,
      "term": 3, "leaderId": 1, "appliedIndex": 128,
      "commitIndex": 128, "lastAppliedTxid": 42 }
  ]
}
```

字段：`nodeId` 本节点号 / `voters` 初始成员表 / `groups[]` 每 dataset 一组——`role`（leader/follower/…）、`isLeader`、`term`、`leaderId`、`appliedIndex`/`commitIndex`（apply/commit 水位，两者相等 = 已追平）、`lastAppliedTxid`（单调事务号，可作副本一致性校准探针）；`runningGroups` 在跑组数。Admin 档端点（启用 ACL 时须管理权限）；未启用集群模式的进程返回 404。

### 边界说明

- **无分片、无分布式事务**：所有节点存同一份数据；跨 dataset 无多库事务；
- **CP 语义**：多数派失联（3 节点挂 2）= 该库不可写、不可选主，恢复多数派后自动续任——可用性让位于一致性；
- **写延迟 +1×RTT**：写经 leader 转多数派确认，相对单机多一跳内网往返；
- **内部消息端点** `POST /cluster/internal/msg/{dataset}`：节点间 raft 消息注入（`X-Cluster-Secret` 头校验，不走用户 auth）——建议集群端口部署在独立网段/安全组；`--cluster-secret` 是共享密钥**非 TLS**（内网明文形态，跨机房或不可信网段须叠加网络层加密）。

---

## 场景七：纯统一网关与插件裁剪部署

当只需对外提供统一 `/v1/*` GVR API、`POST|GET|DELETE /mcp` 及 ON-HDS 因果空间，而不需要暴露兼容 Fuseki 的 `/dataset/*` 与 `/*` 路由时，可关闭内置兼容插件：

```bash
# 从当前源码构建统一服务端
cargo build --release -p rena

# 1) 纯统一网关 + ON-HDS 因果空间（彻底卸载 `rena.compat.fuseki`）
./target/release/rena serve \
  --storage disk --dir ./rena-world-data --port 3080 \
  --compat-fuseki=false

# 2) 按 ID 精细禁用指定插件（可重复指定 --disable-plugin <ID>）
./target/release/rena serve \
  --storage disk --dir ./rena-world-data --port 3080 \
  --disable-plugin rena.compat.fuseki
```

- 启动后通过 `GET /v1/plugins` 核对实际挂载的插件与启用状态（例如 `rena.causal.branches` 是否在列），通过 `/v1/datasets` 与 `/v1/api/causal/v1/datasets/{dataset}/branches` 管理数据集与因果分支；
- 插件清单与自定义扩展写法见 [插件开发与接入](howto/plugin-development.md)，ON-HDS 世界引擎实操见 [ON-HDS 世界因果引擎指南](world-causal-engine.md)。

---

## 数据持久化

- **挂卷**：disk 引擎数据根固定挂到容器内 `/data`（镜像 `VOLUME /data`）；每个 dataset 一个子目录，动态库同根按库名落子目录；
- **WAL / checkpoint**：写入先进 WAL，服务每 60 秒周期 checkpoint + 优雅关停收尾 checkpoint（`docker stop` 10 秒宽限内正常触发）；**重启自动恢复**——WAL 回放 + 页直读，动态创建的数据集随目录扫描自动重注册（含 `unionDefaultGraph` 开关），已删除的库按墓碑标记跳过；
- 被强杀（SIGKILL）残余由周期 checkpoint 兜底，重启仍可恢复到最近一次 checkpoint + WAL。

## 资源护栏（一句话版）

| 参数 | 一句话 |
|------|--------|
| `--max-query-ms N` | 单查询墙钟上限毫秒，超限终止返回 400（0 = 引擎缺省 60s） |
| `--max-query-records N` | 单查询物化行数配额，超限终止（0 = 缺省 2000 万行） |
| `--max-query-memory-mb N` | 单查询内存配额 MB（行数×均行宽 200B 估算口径，与 records 取 min；0 = 关） |
| `--gsp-max-body-mb N` | GSP/bulk-insert 请求体上限 MB（0 = 缺省 2MB；大批量装载可抬高） |

完整参数表与语义详见 [configuration.md](configuration.md)；参数语义 SSOT 为 `crates/rena/src/main.rs` 与 [HTTP API 与 MCP 参考](api-reference.md)。

---

## 原 PySD 系统动力学外置执行器退役说明

自 **`v0.10.4`** 起，旧版独立 PySD 计算执行器（`infra/docker/sd-executor.Dockerfile` 与 `rena_sd.executor_service`）以及 `--sd-worker-*` 参数族、`/dataset/{ds}/sd/*`（统一返回 `404`）、`/ui/assets/world/*`（返回 `410 Gone`）**已正式退役并移除**：

- **因果与数值仿真统一底座**：在线因果推演与数值仿真全面收口至单进程原生 **ON-HDS v2**（`causal/v1/branches` 27 HTTP 操作与统一 `/mcp` 7 枚黄金原语），无需额外部署 Python 仿真执行器或单独维护 `--sd-state-dir`；
- **Web 工作台与鉴权**：`/ui` 新增 **`#panel=workbench`** 世界因果工作台面板（可通过 `--ui-public-origin` 配置反代受信 Origin）；多租户认证详见 [安全教程](howto/security-multitenant.md)（支持 4/5 段 `--auth-file` 主体类型与 `DEC-016`）；
- **XMILE 1.0 离线交换桥接**：`tools/rena-sd` 已收口为纯 Python 3.11+ 标准库离线 CLI，仅保留 `validate` 与 `export` 子命令用于将传统 XMILE 1.0 `.stmx`/`.xmile` 模型编译/转换为 `rena` 声明式本体文件，不再提供在线执行器进程。详见 [系统因果预测工作台教程](howto/system-dynamics.md)。

## 存储格式与升级迁移（`fmt v8`）

当前版本使用 `fmt v8` 存储格式（Linux 默认内置 `tikv-jemallocator`，无需手工设置 `MALLOC_ARENA_MAX`），新实例请使用独立数据卷。若从旧 `v4` / `v5` / `v6` / `v7` 数据目录升级：

- 旧库必须先停写并执行 `rena migrate --from <旧目录> --to <新目录>` 显式只读复制迁移到全新目录，不修改原目录（`v0.10.4` `#87` 已修复 `v4` 空伴生文件容错，`v0.11.0`+ 扩展支持 `v6`/`v7` → `v8` 及 `--from-quiesced-cluster` 整节点迁移）；
- 旧二进制不可读写 `fmt v8` 目录；不同格式代次的 Raft 节点不可混跑；
- 从 `v4`/`v5` 迁移出的目录保留 `inventoryComplete=false`（完整 `/export` 返回 501）；从 `v6`/`v7` 迁移及全新 `fmt v8` 数据集具备 `inventoryComplete=true` 并支持完整空图目录导出。详见 [CLI 参考](cli-reference.md) 与 [物理 dataset 传输与迁移](howto/physical-dataset-transport.md)。
