# 联邦查询（SERVICE 子句）

> 适用版本：**v0.10.5**（沿袭 `0.10.1` `#100` W3C 2026-11 对齐）。前提：两个 rena 实例（或 rena + 任何标准 SPARQL 1.1/1.2 端点）。

rena 支持 SPARQL 1.1 / 1.2 `SERVICE` 联邦查询：`SERVICE <端点>` 子句把内层模式发到远端 SPARQL 端点执行，结果与本地 join。跨 rena 集群与外部端点（Jena/Virtuoso 等）同口径；在 `0.10.1` 中进一步支持解析远端 SPARQL 1.2 Results JSON 返回的 `triple` 项与 `its:dir` 书写方向字面量。

## 安全模型（先读）

- 出站调用受 **host 白名单** 约束：`--service-allowed-host <HOST>`（可重复）。**缺省 = 仅 loopback**（127.0.0.1/localhost/::1）——本机双实例/回环开箱即用，跨主机必须显式声明（SSRF 守卫 fail-closed）。
- 超时 10s；结果行上限 100k（远端大结果不撑爆本机）。
- 错误语义：`SERVICE SILENT` = 远端失败/白名单拒绝 → 空解（外层行存活）；非 SILENT → 查询错误。

## 逐步实操

起两个实例（B 载数据，A 发起联邦查询）：

```bash
# 实例 B（数据方）
rena serve --storage memory --port 3191 --dataset-name shared
# 实例 A（查询方；跨主机时把 127.0.0.1 换对端 host 并在 A 加 --service-allowed-host）
rena serve --storage memory --port 3190
```

B 写入数据：

```bash
curl -X POST 'http://127.0.0.1:3191/dataset/shared/data?default' \
  -H 'Content-Type: text/turtle' \
  --data-binary '@prefix ex: <http://e/> . ex:a ex:name "Alan" .'
# → 200/201
```

A 发起联邦查询（本地谓词 + 远端 join）：

```bash
curl -X POST 'http://127.0.0.1:3190/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'SELECT ?s ?n WHERE { SERVICE <http://127.0.0.1:3191/dataset/shared/query> { ?s <http://e/name> ?n } }'
# → 200，结果含 {"s": "http://e/a", "n": "Alan"}
```

## 变量端点与下推

- `SERVICE ?ep`：端点来自绑定变量，逐行解析（未绑定行 SILENT 存活/非 SILENT 报错）。
- **VALUES 下推**：外层全部行都绑定且内层引用的变量，自动注入远端调用（`VALUES (?s) { ... }`，≤256 行/1024 值恒不劣才注入；blank node 与 triple term 不做跨端 VALUES 下推，保守走本地 join）——远端只算相关候选，不拉全量。

## RDF 1.2 联邦查询（`triple` 与 `its:dir` 解码）

在 `v0.10.1`（`#100`）中，联邦 `SERVICE` 客户端向远端请求 `application/sparql-results+json` 并完整解码 SPARQL 1.2 结果项：

- **Triple Term 解码**：远端返回的 `{"type":"triple","value":{"subject":...,"predicate":...,"object":...}}`（支持多层嵌套）会被递归解码为本地 `Term::Triple`，可直接参与外层 `<<( ?s ?p ?o )>>` 模式匹配、`TRIPLE()` / `SUBJECT()` / `PREDICATE()` / `OBJECT()` 与 `sameTerm` 连接。
- **书写方向字面量（`its:dir`）保留**：远端返回的 `{"type":"literal","value":"...","xml:lang":"ar","its:dir":"rtl"}` 会保留 `BaseDir`（`ltr`/`rtl`），在本地可继续用 `LANGDIR()`、`hasLANGDIR()` 或与本地 `@ar--rtl` 字面量等值 join。

```bash
# 实例 B 写入含 RDF 1.2 triple term 与书写方向标签的事实
curl -s -X POST 'http://127.0.0.1:3191/dataset/shared/data?default' \
  -H 'Content-Type: text/turtle; version=1.2' \
  --data-binary '@prefix ex: <http://e/> . @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    ex:c1 rdf:reifies <<( ex:a ex:note "مرحبا"@ar--rtl )>> ; ex:source "remote" .'

# 实例 A 通过 SERVICE 拉取远端 triple term 与 @ar--rtl，并在本地抽取方向与主语
curl -s -X POST 'http://127.0.0.1:3190/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'PREFIX ex: <http://e/>
    PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
    SELECT ?t (SUBJECT(?t) AS ?sub) ?note (LANGDIR(?note) AS ?dir) WHERE {
      SERVICE <http://127.0.0.1:3191/dataset/shared/query> {
        ?c rdf:reifies ?t .
        BIND(OBJECT(?t) AS ?note)
      }
    }'
# → ?t 为 triple 项 ?sub=<http://e/a> ?note="مرحبا"@ar--rtl ?dir="rtl"
```

## 验证

```bash
# 白名单拒绝面（默认 loopback-only——非白名单 host 失败）
curl -X POST 'http://127.0.0.1:3190/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'SELECT ?s WHERE { SERVICE <http://192.0.2.1/query> { ?s ?p ?o } }'
# → 4xx/5xx（SSRF fail-closed）
```

## 边界

- 内层支持 BGP/FILTER/OPTIONAL/UNION/VALUES 等子集序列化下发；不可序列化形态（属性函数算子、`triple term` / `reified` 模式常量等）非 SILENT 报错、SILENT 空解（fail-closed 不静默退化）。
- 结果出口 = `application/sparql-results+json` 消费（SELECT/ASK 面，支持 SPARQL 1.2 `triple` 与 `its:dir`）。
