# 用真实模型给知识图节点打分排序（rena:score）

> 结果预览：半小时内用 Python 标准库搭一个独立 scorer provider 服务，挂到
> rena 的 `--scorer-provider` 上，然后在 SPARQL 里用 `?node rena:score
> "model@version"` 让真实模型（关键词规则、本地推理服务或 OpenAI 兼容重排器）
> 对候选节点打 [0,1] 分并按 `?rena_score` 降序输出——符号条件先筛、模型殿后，
> 缓存与 Prometheus 指标齐备。
> 适用版本：**v0.10.5**。
> 深入链接：[api-reference §2A](../api-reference.md#2a-扩展函数property-function与时态自演化查询)
> · [统一 API 网关标准](../../02-design/api/rena-api-standard.md)
> · [SPARQL 1.1 Query](https://www.w3.org/TR/sparql11-query/)。

## 你将构建/达成

- 一个约 50 行、零第三方依赖的独立 scorer provider（`POST /score`，标准库
  `http.server` 即可），可用任意打分逻辑替换；
- rena 服务经 `--scorer-provider` 装配，`GET /$/neurosym/models` 可发现、
  key 只经环境变量注入且端点永远只显示 `redacted`；
- 完整查询链路：符号条件先筛候选（ScorePipe 候选流）→ scorer 只打候选 →
  `ORDER BY DESC(?rena_score)`；
- 验证缓存命中/TTL、provider 故障 fail-closed、Prometheus 计量真实性
  （纯缓存命中不计为模型调用）与 `EXPLAIN ANALYZE` 的 `score_calls[].cache`。

## 前置

- rena **v0.10.5**（`rena serve`）；
- Python 3（provider 用标准库，不需要 pip 安装任何包）；
- 两个空闲端口：示例用 `3099`（rena）与 `3101`（provider）。

## 逐步实操

### 1. 搭一个最小 scorer provider

rena 与 scorer 之间的协议（HTTP scorer 协议 v2 定版）只有一条端点：

- 请求：`POST {endpoint}/score`，体为
  `{"candidates":[{"text":"..."}],"context":{"tenant":"..."}}`；
- 响应：`{"scores":[...],"token_usage":N?}`——`scores` 与 `candidates`
  **逐位对应**，值域 `[0, 1]`（NaN/越界 rena 侧会钳制并计数，但 provider 应自律）；
- `text` 是候选节点的文本形态：IRI 原串 / 字面量词法 / bnode `_:label`；
- 若配置了 key，rena 携带 `Authorization: Bearer <key>`；
- **契约**：非 2xx、返回条数与候选数不等 → rena 显式报错，绝不静默错位。

写入 `scorer.py`（完整可运行，打分逻辑 = 关键词权重，可自由替换成模型调用）：

```python
#!/usr/bin/env python3
"""rena scorer provider 最小实现：POST /score → {"scores":[...]}。
启动：python3 scorer.py --port 3101
"""
import argparse, json, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# 关键词权重表——替换成你的真实模型调用即可（ scores 必须 [0,1] 且与候选等长 ）
WEIGHTS = {"sparql": 0.9, "shacl": 0.8, "rdf": 0.6, "graph": 0.4}
BEARER = os.environ.get("SCORER_KEY")  # 可选：设了就校验 Authorization 头

def score(text: str) -> float:
    t = text.lower()
    return round(max((w for kw, w in WEIGHTS.items() if kw in t), default=0.1), 3)

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_a):          # 静默访问日志（生产可自行恢复）
        pass

    def do_POST(self):
        if self.path != "/score":
            self.send_error(404); return
        if BEARER and self.headers.get("Authorization") != f"Bearer {BEARER}":
            self.send_error(401); return
        try:
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
            scores = [score(c.get("text", "")) for c in body.get("candidates", [])]
            out = json.dumps({"scores": scores, "token_usage": len(scores)}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)
        except Exception:
            self.send_error(400)         # 坏 JSON → 4xx，rena 侧按故障处理

if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, required=True)
    ThreadingHTTPServer(("127.0.0.1", p.parse_args().port), Handler).serve_forever()
```

启动并自测：

```bash
python3 scorer.py --port 3101 &
curl -s -X POST http://127.0.0.1:3101/score \
  -H 'Content-Type: application/json' \
  -d '{"candidates":[{"text":"learn sparql today"},{"text":"nothing here"}]}'
# → {"scores": [0.9, 0.1], "token_usage": 2}
```

### 2. 装配 rena

```bash
# key 只走环境变量：RENA_PROVIDER_KEY_{NAME}——name 大写化、非字母数字段折叠为单下划线
export RENA_PROVIDER_KEY_MY_RERANKER='change-me-in-prod'

rena serve --port 3099 \
  --scorer-provider 'my-reranker=http://127.0.0.1:3101,MAXBATCH=64,TIMEOUTMS=5000' \
  --score-cache --score-cache-ttl-secs 1800 --score-cache-entries 50000
```

要点（全部参数见 [configuration.md](../configuration.md)「推理与向量」节）：

| 参数 | 语义 |
|---|---|
| `--scorer-provider NAME=ENDPOINT[,MAXBATCH=B][,TIMEOUTMS=T]` | 可重复装配多个 scorer；`DIM` 对 scorer 不适用；缺省 `MAXBATCH=32`、`TIMEOUTMS=30000`；未知键启动即拒 |
| 版本号 | 固定为 1（v0.2.x 无版本配置面），模型全 ID = `my-reranker@1` |
| `--score-cache` | scorer 经缓存装饰器包裹：键 =（候选全输入哈希, `name@version`），TTL 惰性剔除 + 容量驱逐 |
| `--score-cache-ttl-secs` / `--score-cache-entries` | 缺省 `3600` 秒 / `100000` 条 |

### 3. 播种数据并打分查询

```bash
# 三条候选 + 一条非候选（decoy）。注意：scorer 收到的候选文本 = 节点的
# IRI 原串（见「边界」text 只有词法条），所以把打分维度做进 IRI 本身：
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA {
    <urn:demo:doc-sparql> <urn:demo:kind> <urn:demo:doc> .
    <urn:demo:doc-shacl>  <urn:demo:kind> <urn:demo:doc> .
    <urn:demo:doc-rdf>    <urn:demo:kind> <urn:demo:doc> .
    <urn:demo:decoy>      <urn:demo:kind> <urn:demo:other> .
  }'
# → 204
```

查询形态 = **符号条件先筛 + rena:score 排序**（`?rena_score` 须显式投影）：

```bash
curl -s -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#>
SELECT ?node ?rena_score WHERE {
  ?node <urn:demo:kind> <urn:demo:doc> .
  ?node rena:score "my-reranker@1"
} ORDER BY DESC(?rena_score)'
```

按步骤 1 的权重表（`urn:demo:doc-sparql` 含关键词 sparql → 0.9，依此类推），
结果应为（降序）：

```json
{ "head": { "vars": ["node", "rena_score"] },
  "results": { "bindings": [
    { "node": { "type": "uri", "value": "urn:demo:doc-sparql" },
      "rena_score": { "type": "literal", "value": "0.9" } },
    { "node": { "type": "uri", "value": "urn:demo:doc-shacl" },
      "rena_score": { "type": "literal", "value": "0.8" } },
    { "node": { "type": "uri", "value": "urn:demo:doc-rdf" },
      "rena_score": { "type": "literal", "value": "0.6" } } ] } }
```

注意引擎行为（ScorePipe 候选流）：`?node <urn:demo:kind> <urn:demo:doc>` 先行
筛出 3 条候选，scorer 请求的 `candidates` 数组**只含这 3 条**（文本 = 各自的
IRI 原串）——`urn:demo:decoy` 不进请求。省 provider 成本，就这么来的。

### 4. 模型发现与 secret 状态

```bash
curl -s http://127.0.0.1:3099/$/neurosym/models
```

```json
{ "models": [ {
    "name": "my-reranker", "version": 1, "model_id": "my-reranker@1",
    "kind": "http", "endpoint": "http://127.0.0.1:3101",
    "key": "redacted",
    "dim": null, "max_batch": 64, "timeout_ms": 5000 } ] }
```

- `key` 只有两种状态：`"redacted"`（已配 env）或 `"unset"`——**key 本体永远
  不会出现在端点、日志或任何输出里**；
- 未装配任何 provider 时该端点 404（「未挂载」与「空列表」是两个可区分状态）；
- 只读发现，不发探测请求（不会白打 provider）。

### 5. 缓存、指标与 EXPLAIN ANALYZE

把步骤 3 的查询原样再发一次——结果相同，但 provider 侧没有新请求（缓存命中）。
TTL 到期后同一查询会重新进入 provider。

Prometheus 计量（`GET /$/metrics`）：

```bash
curl -s http://127.0.0.1:3099/$/metrics | grep '^rena_neurosym'
# rena_neurosym_calls_total{kind="scorer",model="my-reranker@1",status="ok"} 1
# rena_neurosym_latency_ms_bucket{kind="scorer",model="my-reranker@1",le="..."} ...
```

- `rena_neurosym_calls_total{model,kind,status}` / `rena_neurosym_latency_ms{model,kind}`
  ——**只计真实外部 scorer 请求**：纯缓存命中不增加计数；
  `status` 为 `ok` / `error`；
- 运行统计进查询计划分析：

```bash
curl -s -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'explain=true' --data-urlencode 'analyze=true' \
  --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE { ?node <urn:demo:kind> <urn:demo:doc> . ?node rena:score "my-reranker@1" }'
# → {"plan": {...含 ScorePipe 与 OrderBy 节点...},
#    "score_calls": [ { "model": "my-reranker@1", "calls": 1, "candidates": 3,
#                        "elapsed_ms": ..., "cache": {"hits": 3, "misses": 3} } ]}
```

`score_calls[].cache.{hits,misses}` 按模型细分，在启用 `--score-cache` 时返回。

### 6. 故障行为：fail-closed

让 provider 故障（停掉进程，或让它返回 500 / 错误条数），再发查询：

- provider 返回非 2xx → 查询得到 **500**，响应体明确指认（含 `500`/`provider`
  字样）；
- `scores` 条数 ≠ `candidates` 条数 → 同样 **500**（不静默错位对齐）；
- 停掉 provider 进程 → 连接失败同走 **500**——但注意启用 `--score-cache` 时
  **TTL 内的同查询会命中缓存返回 200**，要先 `INSERT DATA` 一条新候选改变
  候选集（强制缓存 miss）再查；
- 查询引用未注册的模型名（如 `"no-such@1"`）→ **400**（ScorerNotFound，
  绝不静默换语义）；未装配任何 `--scorer-provider` 时同理；
- v0.2.x 失败策略恒为显式报错（error 态）；`error` 计数照常进
  `rena_neurosym_calls_total`。

## 验证（精确断言式）

| 检查 | 断言 |
|---|---|
| `/$/neurosym/models` | `models[0].model_id == "my-reranker@1"` 且 `key == "redacted"`；响应全文不含 key 明文 |
| 打分查询 | 恰 3 行，`?rena_score` 降序 0.9 / 0.8 / 0.6（doc-sparql/doc-shacl/doc-rdf） |
| 重复同查询 | provider 日志/计数无第二次请求（cache hit）；`calls_total` 不变 |
| TTL 过期后同查询 | `calls_total{status="ok"}` +1（真实重请求） |
| 停掉 provider 再查询（先插一条新候选强制缓存 miss） | HTTP 500，`calls_total{status="error"}` +1 |
| 未注册模型查询 | HTTP 400 |
| `?explain=true&analyze=true` | `score_calls[0].candidates == 3`；`cache` 字段存在（启用了 `--score-cache`） |
| `--scorer-provider 'x=http://127.0.0.1:3101,FOO=1'` 启动 | 启动失败，报未知键（仅 DIM/MAXBATCH/TIMEOUTMS） |

## 边界与排障

- **超时**：`TIMEOUTMS` 即 reqwest 总/连接超时（也是算子层软限）——本地模型
  推理慢就调大，不要裸奔 30s 缺省。
- **egress 恒 no_proxy**：rena 对 provider 的出站请求不读系统代理（代理劫持
  免疫）——provider 在内网/本机时无需配置 `NO_PROXY`。
- **`text` 只有词法**：scorer 拿到的是节点文本形态（IRI 原串/字面量词法/
  bnode 标签），不是结构化图上下文。需要邻域上下文的打分，先用 SPARQL 把
  上下文物化成文本属性，或让 scorer 反查。
- **批处理**：`MAXBATCH` 上限内批量摊销；ScorePipe 形态下单次查询的候选数 =
  符号筛选后的行数，不是全图主语数。
- **embedding 面如实分层**（不冒充）：
  - `--embedding-provider NAME=ENDPOINT,DIM=N[,MAXBATCH=B][,TIMEOUTMS=T]`
    （可重复，`DIM` **必填**——缺 DIM 启动即拒）注册 OpenAI 兼容 embedding
    provider（rena 调 `POST {endpoint}/v1/embeddings`，生产 adapter 已按
    index 序对齐、维度校验、count 契约实现，应用侧可直接消费 crate API）；
  - 但 rena **服务内当前没有 embedding 消费端点**——注册/发现
    （`/$/neurosym/models`）与生产 adapter 外部链已验证，服务端不会主动调用
    embedding。查询里的 `rena:knn` / `rena:knn_ann` 检索的是图中
    `rena:embedding` 字面量存量向量，与 provider 无关。
- **模型版本切换**：替换模型时使用新的 `NAME` 重新配置并在重启后生效（同名注册覆盖，版本恒为 `@1`）。
- **多 scorer**：`--scorer-provider` 可重复；缓存池按模型键隔离，analyze 的
  `cache` 字段按模型细分。

## 深入

- 查询函数表（knn/knn_ann/ppr/score/bestCandidate）：
  [api-reference §2A](../api-reference.md#2a-扩展函数property-function与时态自演化查询)；
- scorer/embedding 协议与端点契约：[统一 API 网关标准](../../02-design/api/rena-api-standard.md)；
- 全部 CLI 参数与默认值：[configuration.md](../configuration.md)；
- 权限相关：`/$/neurosym/models` 为 Admin 档端点——启用 ACL 时的授权见
  [security-multitenant](security-multitenant.md)。
