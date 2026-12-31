# 拼装 GraphRAG 检索模式（向量检索 × 图扩散 × 置信度择优）

> 本教程演示如何用 rena 的三个机制原语——`rena:knn`/`rena:knn_ann`（向量 kNN）、
> `rena:ppr`（个性化 PageRank 图扩散）、`rena:bestCandidate`（多候选置信度择优）——
> 在一个实例上拼出「实体检索 → 子图扩展 → 重排 → 演进」四步 GraphRAG 检索管线。
> 适用版本 **v0.10.5**。
>
> **边界纪律（如实）**：rena 提供的是**机制与协议**（SPARQL 属性函数、RDF 1.2
> annotation、GSP 端点），**不内置、也不宣称内置任何 "GraphRAG 产品语义"**——
> 分块策略、提示词、候选生成逻辑属于应用层。语义层（对话式记忆 schema）有一个
> 可选参考实现 `rena-agent-sdk` crate（见文末），不进服务端装配。
>
> 深入：[api-reference §2A 扩展函数](../api-reference.md#2a-扩展函数property-function与时态自演化查询) ·
> [统一 API 网关标准](../../02-design/api/rena-api-standard.md) ·
> [SPARQL 1.1 Query](https://www.w3.org/TR/sparql11-query/) ·
> [GSP](https://www.w3.org/TR/sparql11-http-rdf-update/) ·
> [RDF 1.1 Turtle](https://www.w3.org/TR/turtle/) ·
> [RDF 1.2 概念（annotation 语法）](https://www.w3.org/TR/rdf12-concepts/)

## 你将构建/达成

- 一个跑在 `localhost:3099` 的 rena 实例，装载了一张带**向量锚点**（`rena:embedding`）
  与**多候选置信度注解**（`oag:confidence`，RDF 1.2 annotation 语法）的示例知识图；
- 四步检索管线的完整可复制 SPARQL：①向量召回实体 → ②图扩散扩展子图 →
  ③置信度/时态重排 → ④多候选写入与冲突审查；
- 明确掌握每个原语的参数形态与 fail-closed 行为（形态不符 = 零行，不是报错）。

## 前置

- Docker 可用；`curl` 可用；
- 拉取官方镜像：

```bash
docker build -f infra/docker/Dockerfile -t quay.io/xingdongweitu/rena:0.10.5 .
```

## 逐步实操

### 第 0 步：起实例并装载示例图

```bash
docker run -d --name rena-graphrag-howto \
  -p 3099:3045 \
  -v rena-graphrag-howto-data:/data \
  quay.io/xingdongweitu/rena:0.10.5 \
  serve --storage disk --dir /data --dataset-name default --port 3045

curl -s http://localhost:3099/$/ping
# → {"status":"ok"}
```

示例知识图（默认图）：5 个实体、`ex:knows` 边、标签、以及**二维向量锚点**
（真实场景换成你的 embedding 模型输出，维度任意——引擎按字面量解析）。
向量的承载形态是固定谓语 + simple literal：`(节点, rena:embedding, "v1,v2,...")`。

> curl 载荷统一用 `PREFIX` 关键字形式（Turtle 行首 `@prefix` 的 `@` 会被
> `curl -d/--data-binary` 当作文件引用符）。

```bash
curl -s -X POST 'http://localhost:3099/dataset/default/data?default' \
  -H 'Content-Type: text/turtle' \
  --data-binary 'PREFIX ex: <http://example/kg#>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
PREFIX renav: <https://rena.dev/ns#>
ex:alice ex:knows ex:bob, ex:carol .
ex:bob   ex:knows ex:dave .
ex:carol ex:knows ex:dave .
ex:dave  ex:knows ex:eve .
ex:alice rdfs:label "Alice" .
ex:bob   rdfs:label "Bob" .
ex:carol rdfs:label "Carol" .
ex:dave  rdfs:label "Dave" .
ex:eve   rdfs:label "Eve" .
ex:alice renav:embedding "0.9,0.2" .
ex:bob   renav:embedding "0.8,0.3" .
ex:carol renav:embedding "0.1,0.9" .
ex:dave  renav:embedding "0.7,0.4" .
ex:eve   renav:embedding "0.2,0.8" .'
# → 200（默认图 POST 恒 200）
```

### 第 1 步：实体检索——向量 kNN 召回锚点实体

把用户问题向量化后，用 `rena:knn` 在图内存量向量上做**精确** top-k 欧氏距离检索。
参数是宾语字面量 `"查询向量|k"`；`?node` 是命中实体，`?rena_score` 是距离（**升序**，
与 ppr 相反），必须在 SELECT 显式投影。

```bash
curl -s -X POST 'http://localhost:3099/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?node ?rena_score WHERE {
  ?node rena:knn "0.9,0.2|3"
}'
```

示例图上结果（二维向量手算可验）：`ex:alice`（距离 0.000000）→ `ex:bob`
（≈0.141421）→ `ex:dave`（≈0.282843）。

数据量大时换近似档 `rena:knn_ann`（HNSW 索引；第三段 `ef` 可缺省，缺省 300；
`?rena_score` 语义同上）。disk 引擎上索引经 sidecar 持久化并跨查询缓存：

```sparql
SELECT ?node ?rena_score WHERE {
  ?node rena:knn_ann "0.9,0.2|3|300"
}
```

kNN 结果可直接在**同一查询内**与常规模式 join（例如只要 "ML 主题" 的近邻）：

```sparql
PREFIX rena: <https://rena.dev/fn#>
PREFIX ex: <http://example/kg#>
SELECT ?node WHERE {
  ?node rena:knn "0.9,0.2|3" .
  ?node ex:knows ?mid .              # 与图模式 join：只保留有出边的命中
}
GROUP BY ?node
```

### 第 2 步：子图扩展——rena:ppr 图扩散

以第 1 步召回的实体为**种子**做 Personalized PageRank，让相关实体按图结构扩散
浮出。参数形态 `"seed1,seed2,...|damping?|preds?"`：

- `damping` 缺省 0.5，取值 (0,1) 开区间；
- 第三段**谓语白名单**（可选，逗号分隔的**完整 IRI 词形**——字面量内容不做
  PName 展开）：只沿白名单边扩散，把 `rdfs:label`/`rena:embedding` 这类属性
  字面量边**结构性排除**出排名——生产建议主路径都带白名单；
- 输出 `?rena_score` 为归一分（全图非零分节点 Σ≈1），**降序**；种子自身通常居首；
  零分节点（不连通）被过滤不出现。

```bash
curl -s -X POST 'http://localhost:3099/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'PREFIX rena: <https://rena.dev/fn#>
PREFIX ex: <http://example/kg#>
SELECT ?node ?rena_score WHERE {
  ?node rena:ppr "http://example/kg#alice|0.5|http://example/kg#knows"
}'
```

示例图上：`ex:alice` 居首，`ex:bob`/`ex:carol`（结构对称、同分）次之，`ex:dave`
作为汇聚点再次，`ex:eve` 末位——一条查询拿到"与锚点实体相关的子图"及其结构权重，
应用侧按 `?rena_score` 截断 top-N 送入生成阶段。

图数据在命名图内时，用固定 `GRAPH <IRI>` 上下文路由（图间隔离）：

```sparql
GRAPH <http://example/kg> { ?node rena:ppr "http://example/kg#alice|0.5" }
```

**`v0.10.5` 单请求管道（`PprPipe` + HNSW 参数化，Issue `#137`/`#138`）**：
- `rena:ppr` 第一段支持变量引用 `?seedVar`（如 `?seed rena:knn_ann "0.9,0.1,0.0,0.0|3" . ?node rena:ppr "?seed|0.5"`），执行器自动折叠为 `PprPipe` 管道算子，单次请求内完成 `knn_ann → ppr`，省去两次 HTTP 往返；
- `--storage disk` 上的 HNSW sidecar 在覆写写回时（`#137`）凭 `snapshot_txid` 精确失活并触发单次构建去重重算；高并发读场景可通过 `--hnsw-cache-max-entries` 与 `--hnsw-cache-max-mb` 显式约束进程级缓存上限。

### 第 3 步：重排——rena:bestCandidate 置信度择优 + 时态区间

自演化数据面上，同一 (s,p) 可挂**多个候选值**，各自带 `oag:confidence` 与生效
区间注解（RDF 1.2 annotation `{| |}`，装载产物 = ground triple + reifier 声明 +
注解 quad 三件）。`rena:bestCandidate "S_IRI|P_IRI"` 在候选中取**最高 confidence
单行**输出，`?rena_score` = confidence（注意 `|` 是参数分隔符，IRI 本身不含 `|`；
参数须完整 IRI 词形）：

```bash
curl -s -X POST 'http://localhost:3099/dataset/default/query' \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?obj ?rena_score WHERE {
  ?obj rena:bestCandidate "http://example/kg#dave|http://example/kg#affiliation"
}'
```

候选值带生效区间时，"当前有效值"用半开区间 `[from, until)` 的 FILTER 判定
（dateTime 无时区按 UTC）。先播种 dave 的两任 title 候选（旧值已过期、新值生效中）：

```bash
curl -s -X POST 'http://localhost:3099/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example/kg#>
PREFIX oag: <https://rena.dev/oag#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
INSERT DATA {
  ex:dave ex:title "Researcher" {| oag:validFrom "2025-01-01T00:00:00"^^xsd:dateTime ; oag:validUntil "2026-06-01T00:00:00"^^xsd:dateTime |} .
  ex:dave ex:title "Principal Investigator" {| oag:validFrom "2026-06-01T00:00:00"^^xsd:dateTime ; oag:validUntil "2027-06-01T00:00:00"^^xsd:dateTime |} .
}'
# → 204
```

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
PREFIX oag: <https://rena.dev/oag#>
SELECT ?o WHERE {
  ?r rdf:reifies <<( <http://example/kg#dave> <http://example/kg#title> ?o )>> ;
     oag:validFrom ?f ; oag:validUntil ?u .
  FILTER(?f <= "2026-09-07T00:00:00"^^xsd:dateTime
        && "2026-09-07T00:00:00"^^xsd:dateTime < ?u)
}
# → 单行 "Principal Investigator"（旧值区间已过，被 FILTER 排除）
```

### 第 4 步：演进——LLM/多信源写入多候选

新候选**不覆盖**旧值——写入即挂置信度（或生效区间）注解，保留证据链：

```bash
curl -s -X POST 'http://localhost:3099/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example/kg#>
PREFIX oag: <https://rena.dev/oag#>
INSERT DATA {
  ex:dave ex:affiliation ex:InstA {| oag:confidence 0.7 |} .
  ex:dave ex:affiliation ex:InstB {| oag:confidence 0.9 |} .
}'
# → 204
```

此刻第 3 步查询返回单行 `(ex:InstB, 0.900000)`。候选堆积会让 (s,p) 桶变宽——
定期跑**冲突检测模板**做数据治理（同 (s,p) 多候选检出）：

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX oag: <https://rena.dev/oag#>
SELECT ?s ?p (COUNT(?o) AS ?n) WHERE {
  ?r rdf:reifies <<( ?s ?p ?o )>> ; oag:confidence ?c .
}
GROUP BY ?s ?p HAVING(COUNT(?o) > 1)
```

### 第 5 步：收尾清理

```bash
docker rm -f rena-graphrag-howto
docker volume rm rena-graphrag-howto-data
```

## 验证（精确断言式）

1. **kNN 序**：第 1 步查询返回恰 3 行，首行 `?node = ex:alice`、`?rena_score = "0.000000"`，
   且三行距离严格递增；
2. **ppr 归一与首序**：第 2 步结果中 `ex:alice` 居首；对所有返回行求
   `?rena_score` 数值和 ≈ 1（±0.001）；
3. **bestCandidate 单行**：写入两个候选后，第 3 步查询恰返回 1 行
   `(ex:InstB, "0.900000")`；
4. **fail-closed 零行**：`?node rena:knn "abc|1"`（向量词法非法）、
   `?node rena:ppr "urn:x|0"`（damping 越界）、
   `?obj rena:bestCandidate "http://example/kg#eve|http://example/kg#age"`
   （eve 无注解候选）——三者都返回**零行**而非报错；
5. **维度不齐跳过**：插入 `ex:ghost rena:embedding "1.0,2.0,3.0"` 后，
   kNN `"0.9,0.2|10"` 不返回 `ex:ghost`。

## 边界与排障

- **形态不符 = 零行（fail-closed）**，不是 400/500：kNN 缺 `|` 分隔、k=0、空向量、
  变量宾语；ppr 坏 damping（0/1/1.5/词法坏）、不存在种子、常量主语、空种子段、
  白名单空项或超三段；bestCandidate 形态不符。排查时先核对参数字面量。
- **ppr 白名单参数须全 IRI 词形**：`"...|ex:knows"` 这类 PName 不展开——写全
  `http://example/kg#knows`；空段（`"|0.5|"`）= 全谓语现状。
- **`rena:knn` 是暴力精确基线** O(N·dim)；性能档用 `rena:knn_ann`（近似，ef 越大
  召回越高、越慢，缺省 300——预注册召回矩阵实测 recall@10 = 1.0）。
- **向量承载 = simple literal** `"v1,v2,..."`（逗号分隔、无 datatype/lang）；
  维度不齐的实体被跳过；非 `rena:embedding` 谓语的三元组与 kNN 无关。
- **`?rena_score` 必须显式投影**，且不投影时部分实现路径不产出该列；kNN 升序
  （距离）与 ppr 降序（重要性）方向相反，别混用。
- **神经打分 `rena:score` 不在本教程范围**：需要 `--scorer-provider` 装配真实
  HTTP 模型（未装配时 400 不静默），另见 api-reference §2A。
- 查询超慢/超配额报 400（文案含「超墙钟/物化行数超配额」）时先收 k、加 LIMIT、
  白名单收窄 ppr 边集——护栏语义见 [operations.md §5](../operations.md#5-性能护栏与调优)。

## 深入

- [api-reference §2A——扩展函数与时态/自演化查询](../api-reference.md#2a-扩展函数property-function与时态自演化查询)：
  五个属性函数速查表 + annotation 数据面全例；
- [统一 API 网关标准](../../02-design/api/rena-api-standard.md) 与属性函数契约说明：
  Agent-KG 机制端点（会话钉扎/MCP/WebSocket streaming）；
- [operations.md §5.3](../operations.md#5-性能护栏与调优)：自演化多候选的数据治理
  建议与查询护栏；
- **语义层参考实现**：`crates/rena-agent-sdk`（turn 对话模型 `append_turn` 与
  recall 检索策略）——**可选**、应用可完全自建替代、数据库二进制不依赖它；
- 行为锁源码（形态与排序的权威定义）：`crates/rena-sparql/tests/spq_ad_knn.rs`、
  `spq_ah_knn_ann.rs`、`spq_ao_ppr.rs`、`spq_ba_ppr_whitelist.rs`、`spq_bs_evolution.rs`；
- W3C：[SPARQL 1.1 Query](https://www.w3.org/TR/sparql11-query/) ·
  [GSP](https://www.w3.org/TR/sparql11-http-rdf-update/) ·
  [RDF 1.1 Turtle](https://www.w3.org/TR/turtle/) ·
  [RDF 1.2 Concepts](https://www.w3.org/TR/rdf12-concepts/)（`{| |}` annotation）。
