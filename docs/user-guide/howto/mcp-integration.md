# 把你的 Agent / 客户端通过 MCP 接入 rena

> **0.10.4 统一 MCP 提示**：当前**推荐主入口**为进程级统一网关 **`POST|GET|DELETE /mcp`**（默认暴露 **7 枚黄金原语**：`world_dataset` + `world_context` / `world_stage` / `world_rehearse` / `world_commit` / `world_plan` / `world_timeline`；装配 `--oag-tools-file` 时自动挂载 `OagToolsPlugin` 并按原始 `oag:name` 暴露 OAG 工具，同时受 `DEC-016` 三层权限裁剪约束；`--compat-fuseki=false` 时仍完全在线）。旧 Fuseki 兼容入口 `/dataset/{ds}/mcp` 已进入废弃维护态（响应携带 `Deprecation: true`、`Link: </mcp>; rel="successor-version"` 与 `X-Rena-Deprecated` 响应头，无 `Sunset` 头），请新接入统一迁移至 `/mcp`。详见 [ON-HDS 世界因果引擎指南](../world-causal-engine.md) 与 [统一网关标准](../../02-design/api/rena-api-standard.md)。

> 结果预览：使用统一网关 `/mcp` 完成 `initialize → tools/list → tools/call`（以及兼容模式下通过 `/dataset/{ds}/mcp` 调用 OAG Turtle 工具）全链，所有调用受 `DEC-016` / ACL 控制并写入审计图。适用版本 **v0.10.5**。深入：[API 速查 §0A/§6B](../api-reference.md#0a-自研统一-api-与-mcp-网关rena-apiserver) · [统一 API 网关标准](../../02-design/api/rena-api-standard.md) · [MCP 官方规范](https://modelcontextprotocol.io)（注意：MCP 不是 W3C 标准）。

## 你将达成

成功后你会看到：

1. `initialize` 返回 `200` + `text/event-stream` 响应，携带 `Mcp-Session-Id` 响应头，`serverInfo.name = "rena-mcp"`；
2. `tools/list` 列出你在 `--oag-tools-file` 里定义的工具（与 `GET /dataset/{ds}/oag/tools` 完全一致的名字集合）；
3. `tools/call` 调用 `lookup` 工具，返回 `{"result":{"content":[{"type":"text","text":"...SPARQL Results JSON..."}],"isError":false}}`；
4. `DELETE /dataset/{ds}/mcp`（带 `Mcp-Session-Id`）返回 `202`，旧 session 再请求 `404`；
5. 审计图 `urn:rena:oag:audit` 里出现一条 `toolType="mcp"` 的 ToolCall 记录。

## 前置与双入口架构（请先选择你要接入的 MCP 端点）

rena 当前提供两类 Streamable HTTP（`rmcp 3.12.0`）MCP 入口，定位互不冲突：

| 入口 | 所属层 | 需要的前置参数 | 适用场景 |
|---|---|---|---|
| **`POST\|GET\|DELETE /mcp`**（**v0.10.4 统一网关主入口**） | `rena-apiserver` 统一网关 | `--compat-fuseki=false` 时仍在线；若加载 `--oag-tools-file` 自动挂载 `OagToolsPlugin`（`rena.oag.tools`） | 暴露 **7 枚黄金原语**（`world_dataset` + `world_context/stage/rehearse/commit/plan/timeline`）+ 按原始 `oag:name` 桥接的 OAG 工具（禁止占用 `world_*`），受 `DEC-016`（`--auth-principal`、`X-Rena-MCP-Profile`、`X-Rena-On-Behalf-Of`）三层单调夹紧约束 |
| **`POST\|GET\|DELETE /dataset/{ds}/mcp`**（**Fuseki 兼容层·已标废弃**） | `rena.compat.fuseki` 兼容层 | 需传 `--oag-tools-file <PATH>`；响应附 `Deprecation: true`、`Link: </mcp>; rel="successor-version"`、`X-Rena-Deprecated` | 兼容早期 OAG Turtle 客户端调用；新客户端请改接统一 `/mcp` + `OagToolsPlugin` |

### 快速体验统一网关 `POST /mcp`（7 枚黄金原语 + OAG 桥接 + DEC-016）

```bash
# 1) 编译并启动统一服务端 `rena`
cargo build --release -p rena
./target/release/rena serve --storage disk --dir ./rena-world-data --port 3080 \
  --auth ops:pass --auth-principal "default:ops=human_author:author"

# 2) 初始化统一 /mcp 会话（提取响应头 Mcp-Session-Id；可带 X-Rena-MCP-Profile 显式降档）
curl -i -X POST http://127.0.0.1:3080/mcp \
  -u ops:pass \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"agent","version":"0.10.5"}}}'
```

携带返回的 `Mcp-Session-Id` 头调用 `tools/list` 即可发现 7 枚内置原语（`world_dataset`、`world_context`、`world_stage`、`world_rehearse`、`world_commit`、`world_plan`、`world_timeline`）以及通过 `--oag-tools-file` 动态装配的 OAG 工具（保留原始 `oag:name`；其中 `oag:perspectiveSafe true` 可供 `Agent` 档案可见，未标记时仅对 `Author`/`Admin` 档案可见）。当调用方请求 `X-Rena-MCP-Profile` 高于凭据允许上限时，网关按 `min(credential_max_profile, requested)` 执行单调裁剪。ON-HDS 全流程详参 [world-causal-engine.md](../world-causal-engine.md)。

---

## 兼容旧客户端：`/dataset/{ds}/mcp` 废弃路径（推荐迁移至 `/mcp`）

> 注意：以下示例展示兼容层端点 `/dataset/{ds}/mcp` 的调用形态；`v0.10.4` 起该端点响应头固定携带 `Deprecation: true`、`Link: </mcp>; rel="successor-version"` 与 `X-Rena-Deprecated`（未设 `Sunset`）。搭配统一 `/mcp` 的 `--oag-tools-file` 会在保留 OAG 工具原名的同时按 `ActionTool -> Write`、`Data/Logic -> Read` 与 `DEC-016` 校验权限。

- **rena v0.10.5**：本地 `cargo build -p rena` 或容器镜像 `quay.io/xingdongweitu/rena:0.10.5`；
- curl（Windows / 存在系统代理的环境注意：对 `127.0.0.1` 的请求可能被代理劫持，必要时前置 `NO_PROXY=127.0.0.1,localhost`——本文示例省略该前缀）；
- 懂 HTTP/JSON；不需要了解 rena 内部。

核心参数（详见 [configuration.md](../configuration.md)）：

| 参数 | 作用 |
|------|------|
| `--oag-tools-file <PATH>` | OAG tools 定义文件（Turtle）。**不传 = tools 面禁用**：`tools/list` 返回空表、`tools/call` 返回 `-32002`。装载 fail-fast（文件非法即启动报错） |
| `--mcp-allowed-hosts <HOSTS>` | MCP Host 校验白名单（DNS rebinding 防护），可重复 + 逗号分隔，如 `rena:3030,example.com`——**不带端口的条目匹配任意端口**。缺省仅 loopback（`localhost`/`127.0.0.1`/`::1`）；传入即**整表替换**缺省集。生产非 loopback 部署（docker/k8s 服务名访问）必须显式配置，否则 403 |
| `--auth <USER:PASS>` | Basic 认证（本教程排障节用到）。MCP 端点属 Read 档 |

## 逐步实操

### 1. 写 tools 定义文件 `tools.ttl`

OAG tool 用 Turtle 定义，三类工具 `oag:DataTool | oag:LogicTool | oag:ActionTool`。下面定义一个 DataTool（`lookup`：按标签查节点）和一个 LogicTool（`expand`：CONSTRUCT 展开）：

```turtle
# tools.ttl
PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/Lookup>
    a oag:DataTool ;
    oag:name "lookup" ;
    oag:description "按标签查节点" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] ;
    oag:auditLevel oag:calls .

<https://ex.dev/tool/Expand>
    a oag:LogicTool ;
    oag:name "expand" ;
    oag:sparql "CONSTRUCT { ?n <https://ex.dev/ns/known> $src } WHERE { ?n <https://ex.dev/ns/label> $src }" ;
    oag:param [ oag:pname "src" ; oag:required true ] .
```

要点：

- `oag:sparql` 里的 `$label` / `$src` 是参数绑定变量（SPARQL VAR2 `$` 形态），调用时按 `oag:pname` 注入；
- `oag:auditLevel oag:calls` = 调用入审计档（`off|calls|full`）。

### 2. 写种子数据 `seed.ttl`

```turtle
# seed.ttl（N-Triples 形态的 Turtle，便于逐行比对）
<urn:demo:a> <https://ex.dev/ns/label> "alpha" .
<urn:demo:a> <https://ex.dev/ns/next> <urn:demo:b> .
<urn:demo:b> <https://ex.dev/ns/next> <urn:demo:c> .
<urn:demo:c> <https://ex.dev/ns/label> "charlie" .
```

### 3. 启动服务

```bash
rena serve --port 3099 --storage memory --dataset-name default \
  --oag-tools-file tools.ttl --load seed.ttl
```

等就绪后探活：

```bash
curl -s http://127.0.0.1:3099/$/health
# → {"status":"ok"}
```

### 4. 对照：HTTP OAG 发现端点（同源锚）

MCP 的工具面与 HTTP OAG 端点是同一 registry，先用 HTTP 看一眼：

```bash
curl -s http://127.0.0.1:3099/dataset/default/oag/tools
# → {"tools":[{"name":"expand",...},{"name":"lookup",...}]}（name 字典序）
```

### 5. initialize（raw curl 握手）

MCP 端点为 `POST|GET|DELETE /dataset/{ds}/mcp`。**POST 必须同时接受 JSON 与 SSE**（`Accept: application/json, text/event-stream` 双含），且 `Content-Type` 必须为 JSON——否则分别 406/415：

```bash
curl -i -X POST http://127.0.0.1:3099/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},
        "clientInfo":{"name":"my-agent","version":"1"}}}'
```

期望（关键断言）：

- 状态行 `HTTP/1.1 200 OK`；
- `Content-Type: text/event-stream`（initialize 走 legacy session 握手，响应是 SSE 流，`data:` 行携带 JSON-RPC result，其中 `serverInfo.name = "rena-mcp"`）；
- 响应头 `Mcp-Session-Id: <session-id>`——**记下这个值**，后续请求要带。

> 传输形态说明：后续 JSON-RPC 请求（`tools/list`、`tools/call` 及 JSON-RPC 错误）的响应同样以 SSE 流返回——`data:` 行携带 JSON-RPC 消息体；本文各步骤 `→ 200 {...}` 展示的都是该 `data:` 行载荷（逻辑消息体），非整包字节形态。唯一的例外是 `server/discover`（单 JSON 响应，见第 8 步）。

### 6. tools/list（带会话 + 协议版本头）

```bash
SID=<上面拿到的 Mcp-Session-Id 值>
curl -s -X POST http://127.0.0.1:3099/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
# → 200，result.tools 与第 4 步 oag/tools 的 name 集合一致
#    （每项含 name/description?/inputSchema——inputSchema 为最小映射：
#     {type:"object", properties:{参数名:{type:"string"}}, required:[...]}）
```

`MCP-Protocol-Version` 当前接受 rmcp 已知的 2024-11-05 至 2026-07-28 五版；非法头 400。

### 7. tools/call 调用 lookup

```bash
curl -s -X POST http://127.0.0.1:3099/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":3,"method":"tools/call",
       "params":{"name":"lookup","arguments":{"label":"alpha"}}}'
# → 200 {"result":{"content":[{"type":"text",
#      "text":"{...sparql-results+json：node=urn:demo:a...}"}],"isError":false}}
```

注意语义分层（排障时区分）：

- **未知工具名 / 非字符串参数值** → JSON-RPC 错误 `-32602`（invalid params）——请求级拒绝，**不入审计**；
- **工具执行失败**（如缺 required 参数）→ 正常返回但 `"isError":true`，text 里是错误文案——**不是协议错误**；
- **registry 未装配**（没传 `--oag-tools-file`）时 `tools/call` → `-32002`。

### 8. server/discover（无会话直查，可选）

```bash
curl -s -X POST http://127.0.0.1:3099/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: server/discover' \
  -d '{"jsonrpc":"2.0","id":4,"method":"server/discover","params":{"_meta":{
        "io.modelcontextprotocol/protocolVersion":"2026-07-28",
        "io.modelcontextprotocol/clientCapabilities":{}}}}'
# → 200 单 JSON 响应（无会话），列出支持的协议版本与 tools capability
```

### 9. DELETE 关闭会话

```bash
curl -i -X DELETE http://127.0.0.1:3099/dataset/default/mcp \
  -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25'
# → HTTP/1.1 202 Accepted（缺 Mcp-Session-Id 头 → 400）

# 旧 session 再发 tools/list：
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:3099/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":5,"method":"tools/list","params":{}}'
# → 404（DELETE 后旧 session 必须失效）
```

### 10. Host 校验：非 loopback 部署必须配置白名单

缺省仅允许 loopback Host。用 `Host: evil.test` 复现拒绝：

```bash
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:3099/dataset/default/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: server/discover' \
  -H 'Host: evil.test' \
  -d '{"jsonrpc":"2.0","id":6,"method":"server/discover","params":{"_meta":{
        "io.modelcontextprotocol/protocolVersion":"2026-07-28",
        "io.modelcontextprotocol/clientCapabilities":{}}}}'
# → 403（default loopback-only）
```

放行做法：启动时加 `--mcp-allowed-hosts "127.0.0.1,localhost,allowed.test"`（整表替换；容器/内网部署把服务名写进去，如 `rena:3030`——不带端口的条目匹配任意端口），再带 `Host: allowed.test` 请求即 200。

### 11. Basic auth（可选）

```bash
# 重启服务并追加 --auth cc:secret，然后不带凭证请求：
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:3099/dataset/default/oag/tools
# → 401

curl -s -u cc:secret http://127.0.0.1:3099/dataset/default/oag/tools
# → 200（MCP 端点同一 auth/ACL 面，Read 档）
```

### 12. 客户端骨架（推荐：官方 SDK，不要手搓协议）

**Rust（rmcp 3.12.0——rena 服务端同源 SDK，E2E 实证形态）**：

```rust
// Cargo.toml: rmcp = { version = "3.12.0", features = ["transport-streamable-http-client-reqwest"] }
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let transport =
        StreamableHttpClientTransport::from_uri("http://127.0.0.1:3099/dataset/default/mcp");
    let client = ClientConfig::default().serve(transport).await?; // 自动 initialize
    let peer = client.peer_info().expect("peer info");
    println!("server: {}", peer.server_info.as_ref().expect("server info").name); // rena-mcp
    let tools = client.list_tools(None).await?;
    for t in &tools.tools { println!("tool: {}", t.name); }
    let args = serde_json::json!({"label": "alpha"});
    let result = client
        .call_tool(CallToolRequestParams::new("lookup")
            .with_arguments(args.as_object().unwrap().clone()))
        .await?;
    println!("{}", result.content[0].as_text().unwrap().text.as_str());
    client.cancel().await?; // 关闭会话
    Ok(())
}
```

**Python（官方 `mcp` 包）**：

```python
# pip install "mcp[cli]"
import asyncio
from mcp import ClientSession
from mcp.client.streamable_http import streamablehttp_client

async def main():
    url = "http://127.0.0.1:3099/dataset/default/mcp"
    async with streamablehttp_client(url) as (read, write, _):
        async with ClientSession(read, write) as session:
            await session.initialize()                     # 握手 + 会话
            tools = await session.list_tools()
            print([t.name for t in tools.tools])           # ['expand', 'lookup']
            result = await session.call_tool("lookup", {"label": "alpha"})
            print(result.content[0].text)                  # SPARQL Results JSON

asyncio.run(main())
```

官方 SDK 自动处理 `initialize`、`Mcp-Session-Id` / `MCP-Protocol-Version` 头、SSE 解析与错误映射——手写 HTTP 只建议用于调试协议细节。

## 验证

- `initialize` 响应：`200` + `Content-Type: text/event-stream` + 非空 `Mcp-Session-Id` 头；流内 result 的 `serverInfo.name == "rena-mcp"`。
- `tools/list` 的工具名集合 == `GET /dataset/{ds}/oag/tools` 的 `tools[].name` 集合（两者同源）。
- `tools/call lookup(label="alpha")` 的 `content[0].text` 解析为 SPARQL Results JSON 后 `results.bindings[0].node.value == "urn:demo:a"`，且 `isError == false`；与直接 `POST /dataset/{ds}/oag/tools/lookup`（body `{"params":{"label":"alpha"}}`）的结果逐字段一致。
- 审计唯一性（成功调用入档，协议级失败不入档）：

```bash
curl -s -X POST http://127.0.0.1:3099/dataset/default/sparql \
  -H 'Content-Type: application/sparql-query' \
  -H 'Accept: application/sparql-results+json' \
  -d 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> {
        ?c <https://rena.dev/oag#tool> "lookup" ;
           <https://rena.dev/oag#toolType> "mcp" } }'
# → n = 1（恰好一次成功 MCP 调用；之前若调过未知工具/坏参数，不会多出记录）
```

> 断言口径：本查询不筛 `callStatus`——「缺 required 参数」探针（第 7 步注意项）属**已解析工具的调用期失败**，会入档一条 `callStatus="error"` 的记录（此后再查本式得 2，查 `callStatus="ok"` 仍得 1）。要复现 `n = 1`，请在本探针之前执行审计查询，或给查询追加 `; <https://rena.dev/oag#callStatus> "ok"`。

## 边界与排障

已知边界（`/dataset/{ds}/mcp`）：

- **不是 W3C 标准**：MCP = Model Context Protocol（Anthropic 规范），rena 实现基于 rmcp 3.12.0 Streamable HTTP 传输；旧 2024-11-05 HTTP+SSE 传输、stdio 传输、OAuth RS 模型、resources/prompts 面均未提供；
- **工具参数只收字符串值字面量**：非字符串 JSON 值（数字/对象等）→ `-32602`；
- **registry 未装配**（无 `--oag-tools-file`）：`tools/list` 返回空表（不是 404），`tools/call` → `-32002`；
- **auth/ACL 为 Read 档**：ActionTool 的写穿透 Read 属已知边界；
- **审计口径**：已解析工具的调用期结果入档（`toolType="mcp"`）；未知工具/坏参数等请求级拒绝不入档。

常见错误对照：

| 症状 | 原因 | 处置 |
|------|------|------|
| `401` | 开了 `--auth` 但请求未带 Basic 凭证 | 加 `-u user:pass` / SDK auth 配置 |
| `403` | Host 不在白名单（非 loopback 部署未配 `--mcp-allowed-hosts`） | 显式配置白名单（整表替换，loopback 也要列回） |
| `404` | DELETE 后复用旧 session；或 dataset 名拼错 | 重新 initialize；核对 URL 中的 `{ds}` |
| `400` | `MCP-Protocol-Version` 不在 2024-11-05 ~ 2026-07-28 五版内；或 DELETE 缺 `Mcp-Session-Id` | 用握手协商到的版本号 |
| `406` | `Accept` 未同时含 `application/json, text/event-stream` | 两个都带上（MCP Streamable HTTP 规范硬条款） |
| `415` | `Content-Type` 不是 `application/json` | 改头 |
| JSON-RPC `-32602` | 未知工具名 / 参数值非字符串 | 核对 `tools/list`；参数一律字符串 |
| JSON-RPC `-32601`（Method not found） | JSON-RPC method 不是 MCP 标准方法（如 `tools/foo`）——由协议层（rmcp SDK）产生 | 核对 [MCP 规范](https://modelcontextprotocol.io) 方法名 |
| JSON-RPC `-32002` | `--oag-tools-file` 未装配 | 启动时挂载 tools 文件 |
| 返回 200 但 `isError:true` | 工具执行失败（典型：缺 required 参数，文案含「参数解析失败」） | 补参数重调——这不是协议错误 |

## 深入

- [API 速查 §6B MCP 端点](../api-reference.md#6b-mcp-端点fuseki-兼容层)——端点表与 curl 最小例；
- [API 参考 §0A/§6B](../api-reference.md#0a-自研统一-api-与-mcp-网关rena-apiserver)——统一网关与 MCP 端点说明；
- [configuration.md](../configuration.md)——`--oag-tools-file` / `--mcp-allowed-hosts` / `--auth` 参数全量；
- [MCP（Model Context Protocol，Anthropic 规范）官方站](https://modelcontextprotocol.io)——协议规范与 Streamable HTTP 传输；
- [agent-memory.md](agent-memory.md)——rena 的 Agent 会话/记忆端点族（与 MCP 互补的 HTTP 直连面）。
