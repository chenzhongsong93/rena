# 用 WebSocket 实时取图邻域

> 结果预览：你的客户端连上 `GET /dataset/{ds}/agent/stream`，用 15 字节二进制帧头 + JSON payload 的私有帧协议发一个 `neighborhood` 请求，毫秒级拿到 `{nodes, edges, truncated}` 邻域结果——loopback warm 连接单跳邻域 send→recv p50 约 0.1ms 量级。适用版本 **v0.10.5**。深入：[API 速查 §6C](../api-reference.md#6c-websocket-streaming) · [统一 API 网关标准](../../02-design/api/rena-api-standard.md) · [RFC 6455（WebSocket 协议）](https://www.rfc-editor.org/rfc/rfc6455.html)。

## 你将达成

成功后你会看到：

1. WebSocket upgrade 成功（`ws://127.0.0.1:3103/dataset/default/agent/stream`）；
2. 发 `{"op":"ping"}` 请求帧，收到同 `txid` 的 Response 帧，payload `{"pong":true,"serverTimeMs":...}`；
3. 发 `{"op":"neighborhood","seed":"urn:t:a","depth":1}`，收到 nodes/edges 精确的单跳邻域（N-Triples 词法）；
4. 发一个未知 op，收到 Error 帧 `{code:"unknown_op"}`，但**连接不断**——下一个 ping 正常响应；
5. 发坏 magic 的帧或文本帧，收到 Error 帧 + `close(1003)`。

## 前置

- rena **v0.10.5**（`rena serve`，`memory` 或 `disk` 引擎均可——本端点无持久化面）；
- Python 3.8+ 与 `websocket-client` 库（`pip install websocket-client`）；或任何能发二进制帧的 WS 客户端；
- Windows / 代理环境注意：对 `127.0.0.1` 的请求可能被系统代理劫持，必要时前置 `NO_PROXY=127.0.0.1,localhost`（curl 示例首次出现处同此）。

**帧协议（钉版，大端）**：

```text
偏移  0      2      3           11          15
      +------+------+-----------+-----------+----------------+
      | magic | type |   txid    | payload_  |    payload     |
      | u16   | u8   |   u64     | len u32   |    JSON 字节   |
      +------+------+-----------+-----------+----------------+
      magic = 0x524E（"RN"），帧头共 15 字节，多字节整数字段一律大端
```

| type | 名称 | 方向 | payload |
|------|------|------|---------|
| `0x01` | Request | C→S | `{"op":"ping"}` 或 `{"op":"neighborhood","seed":"<IRI>","depth?":≤3,"limit?":≤10000}` |
| `0x02` | Response | S→C | ping → `{"pong":true,"serverTimeMs":<epoch ms>}`；neighborhood → `{"nodes":[...],"edges":[[s,p,o],...],"truncated":bool}` |
| `0x03` | Error | S→C | `{"code":...,"message":...}`——`txid` 原样回 |
| `0x04` | Notification | S→C | 预留（订阅推送 v3，勿发勿等） |

语义要点（写客户端前必读）：

- **仅二进制帧**：文本帧 → Error `{code:"protocol", message:"binary frames only"}` + `close(1003)`；
- **payload 级错误不 close**：depth/limit 超界、seed 非法、JSON 坏、未知 op → Error 帧后连接继续服务（code ∈ `invalid_params` / `bad_payload` / `unknown_op`）；
- **帧级错误 close(1003)**：坏 magic、帧截断、len 与实际不符、type 非 `0x01`、文本帧 → Error 帧（code `protocol`）+ 关闭；
- **neighborhood 在默认图最新视图上 BFS**（无会话语义、不绑快照——与 `/agent/memory/context` 的钉扎快照不同；BFS 本体与 HTTP context 端点同一单源函数，结果逐字段同源）；
- `depth` 缺省 1（上限 3）、`limit` 缺省 1000（上限 10_000）；Term 一律 N-Triples 词法（IRI 带尖括号、字面量带引号）；
- auth：开了 `--auth` 时 upgrade 请求须带 `Authorization: Basic ...`，否则 HTTP `401`（upgrade 阶段即拒绝）。

## 逐步实操

### 1. 启动服务并预置数据

```bash
# seed.ttl
cat > seed.ttl <<'EOF'
<urn:t:a> <https://ex.dev/ns/label> "alpha" .
<urn:t:a> <https://ex.dev/ns/next> <urn:t:b> .
<urn:t:b> <https://ex.dev/ns/next> <urn:t:c> .
<urn:t:c> <https://ex.dev/ns/label> "charlie" .
EOF

rena serve --port 3103 --storage memory --dataset-name default --load seed.ttl
```

### 2. 连接并跑通 ping / neighborhood

保存为 `ws_demo.py`：

```python
#!/usr/bin/env python3
# 依赖：pip install websocket-client
"""rena WebSocket streaming 最小客户端：帧编解码 + ping/neighborhood。"""
import json
import struct
import sys

import websocket  # websocket-client 库

URL = "ws://127.0.0.1:3103/dataset/default/agent/stream"

MAGIC = 0x524E           # "RN"
TYPE_REQUEST = 0x01      # C→S 请求帧（服务端只接受 0x01）
TYPE_RESPONSE = 0x02     # S→C 响应帧
TYPE_ERROR = 0x03        # S→C 错误帧
HEADER_LEN = 15          # magic u16 + type u8 + txid u64 + len u32


def encode(txid: int, payload: dict) -> bytes:
    body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    return struct.pack(">HBQI", MAGIC, TYPE_REQUEST, txid, len(body)) + body


def decode(frame: bytes):
    assert len(frame) >= HEADER_LEN, f"帧截断：{len(frame)} 字节 < 头 {HEADER_LEN} 字节"
    magic, ftype, txid, length = struct.unpack(">HBQI", frame[:HEADER_LEN])
    assert magic == MAGIC, f"帧 magic 非法 0x{magic:04X}"
    payload = frame[HEADER_LEN:HEADER_LEN + length]
    assert len(payload) == length, "帧长度不符"
    return ftype, txid, json.loads(payload)


def request(ws, txid: int, payload: dict):
    ws.send_binary(encode(txid, payload))
    ftype, rtxid, body = decode(ws.recv())
    if rtxid != txid:
        raise RuntimeError(f"txid 不匹配：发 {txid} 收 {rtxid}")
    return ftype, body


def main():
    ws = websocket.create_connection(URL)  # 开了 --auth 时加 header=["Authorization: Basic ..."]
    try:
        print("ping      ->", request(ws, 1, {"op": "ping"}))
        # → (0x02, {'pong': True, 'serverTimeMs': 1757...})

        ftype, body = request(ws, 2, {
            "op": "neighborhood", "seed": "urn:t:a", "depth": 1, "limit": 100})
        print("neighborhood ->", (hex(ftype), body))
        # → (0x2, {'nodes': ['<urn:t:a>', '<urn:t:b>', '"alpha"'],
        #          'edges': [['<urn:t:a>', '<https://ex.dev/ns/label>', '"alpha"'],
        #                    ['<urn:t:a>', '<https://ex.dev/ns/next>', '<urn:t:b>']],
        #          'truncated': False})

        # payload 级错误：连接不断，可继续请求
        print("bad depth ->", request(ws, 3, {"op": "neighborhood",
                                              "seed": "urn:t:a", "depth": 9}))
        # → (0x3, {'code': 'invalid_params', 'message': 'depth must be <= 3'})
        print("ping 续航 ->", request(ws, 4, {"op": "ping"}))
        # → (0x02, {'pong': True, ...})
    finally:
        ws.close()


if __name__ == "__main__":
    sys.exit(main())
```

运行：

```bash
python ws_demo.py
```

### 3. 观察帧级错误（对照实验，可选）

在同一连接上手工发送坏帧即可复现两类关闭：

```python
# 坏 magic：把首字节改坏
frame = bytearray(encode(9, {"op": "ping"})); frame[0] = 0x00
ws.send_binary(bytes(frame))
print(decode(ws.recv()))   # → (0x3, {'code': 'protocol', 'message': '帧 magic 非法（期望 0x524E，实得 0x004E）'})
print(ws.recv())           # → Close 帧，code=1003（之后连接终止）

# 文本帧（新连接）：
ws2 = websocket.create_connection(URL)
ws2.send("not-binary")
print(decode(ws2.recv()))  # → (0x3, {'code': 'protocol', 'message': 'binary frames only'})
print(ws2.recv())          # → Close 1003
```

### 4. auth 形态（可选）

```bash
rena serve --port 3103 --storage memory --dataset-name default --load seed.ttl --auth demo:secret
```

```python
import base64
token = base64.b64encode(b"demo:secret").decode()
ws = websocket.create_connection(
    URL, header=[f"Authorization: Basic {token}"])  # 不带 → upgrade 阶段 HTTP 401
```

## 验证

看到以下全部成立即成功（断言式，与 rena 真实 E2E 同口径）：

- ping 响应帧 `type == 0x02`、`txid` 与请求一致、`body["pong"] is True`；
- `seed="urn:t:a", depth=1` 的 neighborhood：`nodes` 集合**精确**等于 `{'<urn:t:a>', '<urn:t:b>', '"alpha"'}`（depth=1 不越界到 `urn:t:c`）；`edges` 恰 2 条且含 `["<urn:t:a>", "<https://ex.dev/ns/label>", "\"alpha\""]` 与 `["<urn:t:a>", "<https://ex.dev/ns/next>", "<urn:t:b>"]`；`truncated is False`；
- 未知 op（`{"op":"unknown"}`）→ Error 帧 `code == "unknown_op"`，随后 ping 仍成功（payload 错不断链）；
- 坏 magic / 文本帧 → Error 帧（code `protocol`）+ Close `1003`，连接终止；
- 与 HTTP 对照：`GET /dataset/default/agent/memory/context?sessionId=...&seed=urn:t:a&depth=1`（会话 refresh 到最新后）与 WS neighborhood 的 nodes/edges/truncated 逐字段一致（同一 BFS 单源）。

## 边界与排障

已知边界：

- **无订阅推送**：v1 是请求-响应式流，`0x04` Notification 预留（推送面 v3）；不要在服务端主动下发前空等；
- **无会话语义**：WS 邻域恒在**最新视图**；需要钉扎快照一致性读时用 HTTP `/agent/memory/context`（见 [agent-memory.md](agent-memory.md)）；
- **只接受 `0x01` 请求帧**：客户端不应发送 `0x02/0x03/0x04` 方向的帧（收到会被当帧级错误断链）；
- WS 升级请求经 auth/ACL 层按 GET → Read 档处理；
- 延迟口径（诚实）：<10ms 条款指本机 loopback、warm 连接（已 upgrade）、服务端处理 p50（实测 0.1ms 量级）；跨机器/高负载请自行压测；
- gRPC 通道（batch AU 定版在册）未实装。

常见错误对照：

| 症状 | 原因 | 处置 |
|------|------|------|
| upgrade 即 HTTP `401` | 服务开了 `--auth`，upgrade 请求未带 Basic 头 | 连接时注入 `Authorization` 头 |
| upgrade 即 HTTP `404` | dataset 名拼错 | 核对 URL `{ds}` 段 |
| 连上即被 close(1003)，Error `binary frames only` | 发了文本帧 | 一律发 Binary 帧 |
| close(1003)，Error `帧 magic 非法` | 首两字节不是 `0x52 0x4E`（注意大端序） | 检查 `struct.pack(">H", 0x524E)` |
| close(1003)，Error `帧长度不符` / `帧截断` | len 字段与实际 payload 不一致，或帧 <15 字节 | len = len(payload JSON 字节)，不含帧头 |
| close(1003)，Error `帧 type 0x.. 非请求帧` | 客户端把 type 写成了 0x02/0x03 等 | C→S 恒 `0x01` |
| Error `invalid_params`（连接仍在） | depth>3 / limit 越界 / seed 非绝对 IRI / 缺 seed | depth≤3、limit∈1..=10000、seed 用绝对 IRI |
| Error `unknown_op`（连接仍在） | op 不是 `ping`/`neighborhood` | 核对 op 拼写 |
| Error `bad_payload`（连接仍在） | payload 不是合法 JSON 或缺 `op` 字段 | 校验 JSON |
| 收不到响应 | 客户端在等 Notification 推送 | 本端点为请求-响应式——发 Request 才有 Response |

## 深入

- [API 速查 §6C WebSocket streaming](../api-reference.md#6c-websocket-streaming)——帧格式表与示例帧；
- [API 参考 §6C WebSocket Streaming](../api-reference.md#6c-websocket-streaming)——端点与帧格式说明；
- [RFC 6455 The WebSocket Protocol](https://www.rfc-editor.org/rfc/rfc6455.html)——WebSocket 基础协议（close code 1003 = unsupported data）；
- [agent-memory.md](agent-memory.md)——钉扎快照一致性读 + 会话生命周期；
- [mcp-integration.md](mcp-integration.md)——工具发现/调用面的 MCP 接入。
