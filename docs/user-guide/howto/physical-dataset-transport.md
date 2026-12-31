# 物理 dataset 传输与 v6 迁移（v0.10.5）

> 本教程说明完整物理快照导出（`GET /dataset/{ds}/export`，默认 `rena-physical-dataset/1` 与 `0.10.1 #93` 新增 `?profile=rena-physical-dataset/2`）、版本钉扎以及从旧格式目录升级至 `fmt v6` 的操作契约（含 `0.10.3 #107` 空白节点规范化及 `0.10.4 #87` `v4` 只读迁移修复）。公开接口参考：[HTTP API 与 MCP 参考](../api-reference.md) 与 [统一 API 网关标准](../../02-design/api/rena-api-standard.md)。

## 1. 选择物理出口

SPARQL union default、`CONSTRUCT` 或分别调用 GSP 不能替代完整 dataset 出口：即使使用 RDF 1.2 HTTP 六格式协商（`text/turtle`、`application/n-triples`、`application/rdf+xml`、`application/ld+json`、`application/trig`、`application/n-quads`，含 `; version=1.1|1.2|1.2-basic`），单图 GSP `GET /dataset/{ds}/data` 与查询导出仍只覆盖目标图或查询视图，它们可能混图、混版本、拆散跨图 blank scope，也**无法列出空具名图完整目录**。因此，包含**空具名图完整目录**在内的跨图无损镜像必须走物理导出 `GET /dataset/{ds}/export`（RDF 1.2 场景使用 `?profile=rena-physical-dataset/2`）。使用具有目标 dataset Read 权限的身份调用导出端点；认证开启时给 curl 添加 `--user USER`，按提示输入密码，避免把凭证写入命令示例。

```bash
curl --fail-with-body -H 'Accept: application/json' \
  'http://127.0.0.1:3045/dataset/default/export?maxQuads=100000&maxGraphs=10000&maxBytes=33554432&maxMs=30000' \
  -o dataset-envelope.json
```

默认 caps：100000 quads、10000 named graphs、33554432 bytes、30000 ms。配置可进一步收紧；参数为正十进制整数、不得超服务器 cap（否则 400）。`maxBytes` 计算完整 JSON，不只计算 N-Quads 文本；超限 413、超时/取消 408，失败不得采用为完整结果。

成功 envelope 示例（示意值，不是测量回执）：

```json
{"profile":"rena-physical-dataset/1","complete":true,"physicalDefault":true,"snapshotVersion":42,"storageFormat":6,"namedGraphs":["urn:g","urn:empty"],"quadCount":2,"nquads":"_:shared <urn:p> \"01\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n_:shared <urn:p> \"词\"@zh-Hans <urn:g> .\n"}
```

`namedGraphs` 含空 `urn:empty`；N-Quads 没有它的行仍不能丢掉目录。`snapshotVersion` 是该快照持久 txid，`storageFormat` 是格式代次，`quadCount` 是物理 quad 数。检查 `profile/complete/physicalDefault`，对 `nquads` 使用独立标准 RDF 1.1 N-Quads parser 一次解析整个流；检查 typed lexical `"01"`、语言标签、跨图 blank 身份和同 SPO 多 graph，不做值空间规范化。导入另一库须在同一 dataset blank scope 下处理正文，再显式 CREATE 空 named 图并核对全量目录；此出口没有一键 import envelope 端点。GSP 目标参数会覆盖 quad graph，不能直接把正文 PUT 到一个 GSP 图并宣称完整恢复。

## 2. 钉扎原版本

```bash
curl --fail-with-body -X POST http://127.0.0.1:3045/dataset/default/pins
# 读取返回的 ticketId（不是 version），以实际 ID 替换下例 7
curl --fail-with-body -H 'Accept: application/json' \
  'http://127.0.0.1:3045/dataset/default/export?version=7' -o pinned-envelope.json
curl --fail-with-body -X DELETE http://127.0.0.1:3045/dataset/default/pins/7
```

后续写入 B 不改变票对应的 A 快照、目录和 txid。票释放/失效后 410。`version` 不是任意历史 txid，不能用 JSON 的 `snapshotVersion` 代替 ticketId。

## 3. 旧库显式迁移（`v4..=v7 → v8`，含动态子库混合布局与集群节点根容器）

```bash
# 单机单库迁移（v4/v5 targetFormat=8, inventoryComplete=false；v6/v7 -> v8, inventoryComplete=true）
rena migrate --from /data/existing-v7 --to /data/absent-v8-copy

# 单机根库 + 动态子库混合布局一次性迁出（保留各动态库的 unionDefaultGraph 与 deleted 墓碑）
rena migrate --from /data/existing-v6-mixed --to /data/absent-v8-mixed --include-dynamic-datasets

# 已停写 v6/v7 集群节点根容器整节点迁移（<dir>/<name>/{superblock.dat, raft/}）
rena migrate --from /data/quiesced-cluster-node --to /data/absent-cluster-v8 --from-quiesced-cluster --include-dynamic-datasets
```

源必须存在且格式为 `v4`/`v5`/`v6`/`v7`；目标必须完全不存在（重叠或嵌套路径及符号链接一律 Fail-Closed 拒绝），任何前置校验或搬迁报错均会原子回滚删除全部新建目标目录，源盘全程只读。先获得离线维护窗口并避免源被并发写入。若单机混合目录下未加 `--include-dynamic-datasets`（别名 `--recursive`），默认仅迁移根库、向 `stderr` 告警并在 JSON 中附带 `"skippedDynamicDatasets"`。原目录与旧二进制作为回滚点；不对原目录隐式升级，不将新 `v8` 目录交给旧二进制。

> **v0.10.4 迁移可靠性修复（`#87`）与 v0.11.0 混合布局/集群节点支持（`#194`/`#201`）**：对于由早期 `v4` 引擎创建、且 `superblock` 对应索引槽位计数为 `0` 的旧库，即使 `nodes.dat` / `str_store.dat` / `*.idx` / `tt_store.dat` / `vot.dat` 等 0 字节伴生文件缺失，`rena migrate` 仍以只读模式安全容错完成迁移而不修改原库；当非空索引确实损坏/缺失时，`rena migrate` 同时透出 `v7`/`v6`/`v5`/`v4` 原始诊断错误。`0.11.0` 起统一迁入 `v8` 目标格式，`--include-dynamic-datasets` 覆盖 standalone 混合目录与停写集群节点根容器。

旧 v5 查询与 GSP GET 仍可用、写入拒绝。迁移后的 v6 可恢复物理数据，但历史空图未记录无法追造，`inventoryComplete=false` 必须保留，完整 export 501。只有具有明确完整起点的 fresh v6 才能成功导出完整目录；不能通过重标格式、扫描 quads 或迁移清零未知标志取得 complete。

fresh v6 的 CREATE/INSERT 建图；DELETE 最后 quad 与 CLEAR 保留图；DROP 删除身份；COPY/ADD/MOVE 使用同一事务图目录。目录与数据通过 WAL/MVCC、checkpoint、恢复与 backup/restore 同步可见。

## 4. 失败处理

400 参数非法；401 凭证缺失/错误；403 无 Read；404 dataset 不存在；406 Accept 不接受 JSON；408 超时/取消；410 pin 不存在；413 预算超限；422 不支持词项/blank token 冲突；501 后端/legacy 完整目录不可用；500 内部错误。不要用空文件或部分 body 冒充完整导出。

默认 `profile` 是 RDF 1.1（`rena-physical-dataset/1`），遇 directional literal、quoted/triple term 明确 `422`，不剥离方向。如需无损导出 RDF 1.2 triple term 与 `@lang--dir`，请显式传 `?profile=rena-physical-dataset/2`（`NQuadsStarSerializer`，成功返 `200` 且返回体 `profile` 字段为 `"rena-physical-dataset/2"`）。blank graph name 当前模型不支持。blank serializer 输出一次 `_:`，但同流裸 `b` 与 `_:b` 若是两个不同内部值、输出却碰撞则拒绝，禁止静默合并。自 **`0.10.3`**（`#107`）起，SPARQL Update/GSP 新写入生成的空白节点统一使用合法非 `__` 前缀且放行 `BLANK_NODE_LABEL` 中的 `-` 与非末尾 `.`，物理导出 `v1`/`v2` 与 GSP `GET` 同时对历史已落盘的 `_:__*` 节点执行无冲突 `exp_bn_{n}` 重映射，导出正文可不做空白节点改写直接经 `POST /update` (`INSERT DATA`) 往返导入。

| 传输方式 | 覆盖范围 | 空具名图目录 | RDF 1.2 无损支持与协商 |
|---|---|---|---|
| **HTTP GSP / 查询六格式协商**<br>`GET /dataset/{ds}/data`、`CONSTRUCT`/`DESCRIBE` | 单图或查询子图视图 | 不包含空具名图列表 | 支持 `text/turtle`、`application/n-triples`、`application/rdf+xml`、`application/ld+json`（遇 triple term 返 `406`）、`application/trig`、`application/n-quads`，含 `; version=1.1\|1.2\|1.2-basic`（不兼容返 `406`） |
| **物理导出 `rena-physical-dataset/1`**<br>`GET /dataset/{ds}/export`（默认） | 物理 default + 全部命名图（单不可变快照 + 统一 blank scope） | 完整列出 `namedGraphs[]`（含空图） | 仅 RDF 1.1 N-Quads；遇 triple term 或 `@lang--dir` 返回 **`422`** |
| **物理导出 `rena-physical-dataset/2`**<br>`GET /dataset/{ds}/export?profile=rena-physical-dataset/2` | 同上物理全库快照 | 完整列出 `namedGraphs[]`（含空图） | 启用 `NQuadsStarSerializer` 无损导出 triple term 与 `@lang--dir` |

## 5. 查询范围不等于传输范围

```bash
curl --get --fail-with-body http://127.0.0.1:3045/dataset/default/sparql \
  --data-urlencode 'query=SELECT * FROM <urn:C> WHERE { ?s ?p ?o }' \
  --data-urlencode 'default-graph-uri=urn:A' \
  --data-urlencode 'default-graph-uri=urn:B'
```

URL/form 中重复值全部保留；协议参数在 AST 上覆盖 FROM/FROM NAMED。上例只选择 A/B 为 default，named 一侧为空；不回落 union 或 C。GET/raw POST URL/form POST 使用同一规则。查询选图不改变 export 的物理范围，export 接口不接受选图参数。

### 目录能力与历史完整性分离及升级限制

`has_named_graph_registry` 表示当前视图具备图目录操作能力；`inventoryComplete` 表示历史物理 inventory 的完整性来源，两者相互独立。显式迁移后的 `v6` 虽仍保留 `inventoryComplete=false`，但已具备 `v6` 图目录注册表，可执行 `CREATE`/`CLEAR`/`DROP`/`COPY`/`ADD`/`MOVE`/`INSERT` 与 GSP `PUT`/`DELETE`；仅要求完整历史证明的 `/export` 返回 `501`。`legacy v5` 原目录保持只读，不因迁移副本可写而解除原目录写禁。

GSP 行为对齐（`0.10.1`）：`GET`/`HEAD`/`DELETE /dataset/{ds}/data?graph=<uri>` 对不存在的具名图返回 **`404 Not Found`**（`?default` 槽位恒存在，仍返回 `GET/HEAD 200`、`DELETE 204`）；`PUT /dataset/{ds}/data` 已升级为单事务原子替换（`CREATE SILENT`/`CLEAR SILENT`/`INSERT DATA`），任一步或解析失败整请求回滚零残留。GSP POST：raw 空 body 保持 `204/no-op`；非空 RDF 文本若仅含注释、解析为零 quad，named 目标通过 `CREATE SILENT` 建立身份（新建 `201`、已存在 `200`）。

升级限制：`disk fmt v6` 与 `GraphState Raft codec` 已更新，禁止混跑跨格式版本的 Raft 节点；不承诺跨格式版本滚动升级（rolling upgrade）。请在获批维护窗口离线迁移并保留原目录与旧二进制作回滚点。

Rust 嵌入式 API 注意事项：`quads_to_canonical_string(&[Quad])` 返回 `Result<String, RdfError>`，调用方必须使用 `?` 或显式处理序列化错误，不可将错误降级为空字符串继续计算哈希。
