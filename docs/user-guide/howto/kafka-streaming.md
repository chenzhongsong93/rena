# 用 Kafka 流式摄入把三元组持续灌进 rena

> 结果预览：一条 `--stream-kafka orders=kafka:9092/orders?format=ntriples&batch=50` 参数让 rena 持续消费 Kafka topic——每批消息**单事务**落库 + 游标推进（崩溃重启不重不漏），毒行进死信图不阻断流。你将用 docker 起 Kafka、发 100 条 N-Triples、HTTP COUNT 验证追平、注入毒行看死信、kill rena 后续传验证 `exactly-once`。适用版本 **v0.10.5**。深入：[API 速查 §6D](../api-reference.md#6d-kafka-流式摄入) · [统一 API 网关标准](../../02-design/api/rena-api-standard.md) · [Apache Kafka 文档](https://kafka.apache.org/documentation/)。

## 你将达成

成功后你会看到：

1. `/$/health` 探活通过，rena 日志显示流 `orders` 已启动消费；
2. 发 100 条 N-Triples 后，HTTP `COUNT(*) == 100`，控制图 `urn:rena:sys:stream:orders` 的游标 `offset == 100`；
3. 发 1 条毒行 + 10 条好行：COUNT 继续涨到 110（毒行不阻断），死信图 `urn:rena:sys:stream:orders:deadletter` 里能 GSP 读到毒行原文；
4. kill rena → 停机窗再发 20 条 → 重启：COUNT 精确到 130 不重不漏，游标 = 131（毒行也推进游标）；
5. `/$/metrics` 可见 `rena_stream_records_total{name="orders"}` 等四个流指标。

## 前置

- Docker（起 Kafka 用）；
- rena **含 kafka feature 的二进制**：`cargo build -p rena --features kafka`（不带 `--features kafka` 构建收到 `--stream-kafka` 时会 fail-fast 报错）。使用仓内 Dockerfile 构建镜像默认已编入 `kafka` feature；
- curl（Windows / 代理环境注意：对 `127.0.0.1` 的请求可能被系统代理劫持——本文 curl 统一前置 `NO_PROXY=127.0.0.1,localhost` 环境变量，下文以 `http()` 单源呈现）。

**`--stream-kafka` 参数格式**（可重复，每流名一个摄入任务）：

```text
<name>=<brokers>/<topic>[?from=&format=&batch=&partition=]
# 例：orders=kafka:9092/orders?format=ntriples&batch=50
#    events=10.0.0.1:9092,10.0.0.2:9092/all-events?from=latest&format=turtle
```

| 段 | 取值 | 缺省 |
|----|------|------|
| `name` | 流名，白名单 `[A-Za-z0-9_-]{1,64}`（进控制图/死信图 IRI 段） | 必填 |
| `brokers` | host:port 逗号分隔列表 | 必填 |
| `topic` | Kafka topic | 必填 |
| `from` | `earliest` \| `latest`——无游标时的起始消费点 | `earliest` |
| `format` | `ntriples` \| `nt` \| `turtle`——单条消息的载荷格式 | `ntriples` |
| `batch` | 单批条数，1..=10_000 | 500 |
| `partition` | 绑定分区（v1 单分区） | 0 |

未知参数 / 重复参数 / 非法值 → 启动 fail-fast 精确报错。

**命名图布局**（sys 命名空间）：

- 控制图 `urn:rena:sys:stream:{name}`：游标单点，节点 `<urn:rena:sys:stream:{name}:cursor>` 挂三谓语——`<https://rena.dev/stream#offset>`（下一条待消费 offset = 本批最大 offset+1）、`<https://rena.dev/stream#records>`（累计处理条数）、`<https://rena.dev/stream#updatedAt>`（epoch millis）；
- 死信图 `urn:rena:sys:stream:{name}:deadletter`：每条毒消息一个确定性条目节点 `...:deadletter:{offset}`，挂 `<https://rena.dev/stream#deadletterOffset>` / `<https://rena.dev/stream#sourceCursor>` / `<https://rena.dev/stream#error>` / `<https://rena.dev/stream#payload>`（原文词法截断 512B）。

## 逐步实操

以下端口：Kafka 宿主 `9092`，rena `3105`，dataset 名 `stream-demo`。

### 1. 起 Kafka（KRaft 单节点）

```bash
docker run -d --name rena-kafka -p 9092:9092 \
  -e KAFKA_NODE_ID=1 \
  -e KAFKA_PROCESS_ROLES=broker,controller \
  -e KAFKA_LISTENERS=PLAINTEXT://:9092,CONTROLLER://:9093 \
  -e KAFKA_ADVERTISED_LISTENERS="PLAINTEXT://localhost:9092" \
  -e KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER \
  -e KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT \
  -e KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093 \
  -e KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1 \
  apache/kafka:4.1.0

# 等 Kafka 就绪（能列 topic 即就绪）
until docker exec rena-kafka /opt/kafka/bin/kafka-topics.sh \
    --bootstrap-server localhost:9092 --list >/dev/null 2>&1; do sleep 2; done

# 建 topic（单分区——v1 每流绑单分区）
docker exec rena-kafka /opt/kafka/bin/kafka-topics.sh \
    --bootstrap-server localhost:9092 --create --if-not-exists \
    --topic orders --partitions 1 --replication-factor 1
```

> 注意 `KAFKA_ADVERTISED_LISTENERS` 用 `localhost:9092`——rena 与 producer 都从宿主访问。若 rena 也跑在容器里，把 advertised 地址换成 rena 容器可达的地址。**改宿主映射端口时必须换双监听器形态**：advertised 只能指向一个地址，宿主端口 ≠ 容器端口时（如 `-p 3115:9092` + advertised `localhost:3115`），容器内的 kafka-topics/console 工具会在 metadata 阶段被重定向到容器内不存在的 3115 而无限挂起——须加第二个容器内可达的监听器（如 `PLAINTEXT://:29092` advertised `localhost:29092` 供容器内工具，`EXTERNAL://:9092` advertised `localhost:3115` 供宿主消费）。

### 2. 起 rena（disk + 流摄入）

```bash
cargo build -p rena --features kafka   # 用官方镜像则免
mkdir -p ./stream-demo-data

rena serve --port 3105 --storage disk --dir ./stream-demo-data \
  --dataset-name stream-demo \
  --stream-kafka 'orders=127.0.0.1:9092/orders?format=ntriples&batch=50'

curl -s http://127.0.0.1:3105/$/health
# → {"status":"ok"}
```

### 3. 发 100 条 N-Triples（producer 注意 compression=none）

**关键约束**：rena 消费端（rskafka default-features=false）**无压缩支持**——producer 必须显式 `compression.type=none`，否则消息解不开：

```bash
for i in $(seq 0 99); do
  echo "<http://ex/s$i> <http://ex/p> <http://ex/o$i> ."
done | docker exec -i rena-kafka \
    /opt/kafka/bin/kafka-console-producer.sh \
      --bootstrap-server localhost:9092 --topic orders \
      --producer-property compression.type=none
```

### 4. HTTP COUNT 验证摄入

```bash
http() { NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost curl -s "$@"; }

count() {
  http -X POST "http://127.0.0.1:3105/dataset/stream-demo/sparql" \
    -H "Content-Type: application/sparql-query" \
    -H "Accept: application/sparql-results+json" \
    -d 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' \
    | sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1
}

# 轮询等待追平（摄入是批处理异步的）
until [ "$(count)" = "100" ]; do sleep 1; done; echo "COUNT=100"
```

游标验证（控制图同事务推进）：

```bash
http -X POST "http://127.0.0.1:3105/dataset/stream-demo/sparql" \
  -H "Content-Type: application/sparql-query" \
  -H "Accept: application/sparql-results+json" \
  -d 'SELECT ?o WHERE { GRAPH <urn:rena:sys:stream:orders> {
        ?s <https://rena.dev/stream#offset> ?o } }'
# → o = "100"（下一条待消费 offset；前 100 条 offset 0..99 已提交）
```

### 5. 毒行进死信图（不阻断流）

```bash
# 一条非法 RDF 行 + 10 条好行
echo "this-is-not-rdf poison line !!!" | docker exec -i rena-kafka \
    /opt/kafka/bin/kafka-console-producer.sh \
      --bootstrap-server localhost:9092 --topic orders \
      --producer-property compression.type=none

for i in $(seq 100 109); do
  echo "<http://ex/s$i> <http://ex/p> <http://ex/o$i> ."
done | docker exec -i rena-kafka \
    /opt/kafka/bin/kafka-console-producer.sh \
      --bootstrap-server localhost:9092 --topic orders \
      --producer-property compression.type=none

until [ "$(count)" = "110" ]; do sleep 1; done; echo "COUNT=110（毒行未阻断）"
```

GSP 读死信图（原文可审计）：

```bash
http -H "Accept: application/n-triples" \
  "http://127.0.0.1:3105/dataset/stream-demo/data?graph=urn:rena:sys:stream:orders:deadletter"
# 输出含（原文/错误/offset 俱全）：
# <urn:rena:sys:stream:orders:deadletter:100> <https://rena.dev/stream#payload> "this-is-not-rdf poison line !!!" .
# <urn:rena:sys:stream:orders:deadletter:100> <https://rena.dev/stream#error> "..." .
# <urn:rena:sys:stream:orders:deadletter:100> <https://rena.dev/stream#deadletterOffset> "100" .
# <urn:rena:sys:stream:orders:deadletter:100> <https://rena.dev/stream#sourceCursor> "0" .
```

（`sourceCursor` 为源内游标键——Kafka 流 = 所绑分区号字符串（缺省 `"0"`）；`payload` 超 512B 截断。条目节点四元组全确定性，重放同 offset 产出同 quad 集，幂等零重复。）

### 6. kill / 重启续传（游标与数据同事务 exactly-once）

```bash
# kill rena（Ctrl-C / kill 进程），停机窗内继续产 20 条：
for i in $(seq 110 129); do
  echo "<http://ex/s$i> <http://ex/p> <http://ex/o$i> ."
done | docker exec -i rena-kafka \
    /opt/kafka/bin/kafka-console-producer.sh \
      --bootstrap-server localhost:9092 --topic orders \
      --producer-property compression.type=none

# 同一 --dir 重启（参数同第 2 步）
rena serve --port 3105 --storage disk --dir ./stream-demo-data \
  --dataset-name stream-demo \
  --stream-kafka 'orders=127.0.0.1:9092/orders?format=ntriples&batch=50'

until [ "$(count)" = "130" ]; do sleep 1; done; echo "COUNT=130（不重不漏）"

# 游标 = 131：100 + 10 好 + 1 毒 + 20 ——毒行同样推进游标
http -X POST "http://127.0.0.1:3105/dataset/stream-demo/sparql" \
  -H "Content-Type: application/sparql-query" \
  -H "Accept: application/sparql-results+json" \
  -d 'SELECT ?o WHERE { GRAPH <urn:rena:sys:stream:orders> {
        ?s <https://rena.dev/stream#offset> ?o } }'
# → o = "131"
```

原理：每批消费在**单个写事务**内同时提交「合法 quad + 死信 quad + 游标推进（+ 推理物化 hook）」——崩溃窗口内数据与游标同生共死，重启读游标 offset+1 续传；任一步失败整批回滚，重放安全（RDF 插入集合语义幂等）。

### 7. 指标面

```bash
http "http://127.0.0.1:3105/$/metrics" | grep rena_stream
# rena_stream_records_total{name="orders"} 30        ← 本进程窗口计数（重启清零）
# rena_stream_deadletter_total{name="orders"} 1       ← 同上，进程级
# rena_stream_batch_commit_ms{name="orders"} ...      ← 批提交耗时直方图（含 _bucket/_sum/_count 族）
# rena_stream_offset{name="orders",cursor="..."} 131  ← gauge，跨重启持续
```

四个指标：`rena_stream_records_total{name}` / `rena_stream_deadletter_total{name}` / `rena_stream_batch_commit_ms{name}` 直方图 / `rena_stream_offset{name,cursor}` gauge。计数器是进程级 Prometheus 计数（重启清零——跨重启断言请看 offset gauge 与 COUNT 本身）。

### 8. 收尾清理

```bash
docker rm -f rena-kafka
rm -rf ./stream-demo-data
```

## 验证

看到以下全部成立即成功（断言式，与 rena 官方 e2e harness `scripts/by-stream-e2e.sh` 同口径）：

- W1 真实摄入：COUNT 追平 100 且游标 offset=100；
- W2 死信：毒行后 COUNT 续进 110；死信图含毒行原文（GSP `?graph=urn:rena:sys:stream:orders:deadletter` 可读）；`rena_stream_deadletter_total{name="orders"} 1`（同进程窗口内）；
- W3 崩溃恢复：重启后 COUNT=130 不重不漏、游标=131；
- W4 指标：`/$/metrics` 可见 records_total / deadletter_total / batch_commit_ms / offset gauge 四指标，且 offset gauge=131 跨重启持续。

## 边界与排障

已知边界：

- **绑定 serve 主 dataset**：注册表恰 1 条目——多库/动态建库形态下带 `--stream-kafka` 启动 fail-fast；按流 `?dataset=` 归 v1.1；
- **单分区**：`?partition=` 缺省 0，v1 每流只消费所绑分区（topic 多分区不拒，但其他分区的消息本流不消费）；跨分区全序不保（RDF 集合语义下顺序无关）；
- **producer 必须 compression.type=none**：消费端 rskafka 无压缩面（选型钉版约束）；
- **明确不做**：消费者组 / Kafka 侧 offset 托管（游标在 rena 控制图）、schema registry、SASL/TLS、tombstone 删除流（`record.value=None` 跳过、不计死信）；
- 死信 payload 截断 512B；`?from=latest` 只影响**无游标时**的首决断（有游标恒从游标续传）。

常见错误对照：

| 症状 | 原因 | 处置 |
|------|------|------|
| 启动即退「本构建未启用 kafka feature」 | 二进制无 feature 构建 | `cargo build -p rena --features kafka` 或用官方镜像 |
| 启动 fail-fast 报 spec 解析错误 | 流名含非法字符（仅 `[A-Za-z0-9_-]{1,64}`）/ 未知或重复参数 / batch 越界（1..=10000） | 按参数表改 spec |
| 启动 fail-fast 报多库/动态建库形态 | `--stream-kafka` 与多 dataset 注册/动态建库并存 | 流摄入归单库 serve 形态（v1） |
| COUNT 涨但 = 消息数 − 死信数之外还少 | tombstone（null value）跳过不计 | 正常语义——核对 producer 是否发了 null |
| COUNT 不涨 | producer 压缩未关 / topic 名或分区不符 / advertised listeners 不可达 | 逐项核对第 1/3 步；看 rena 日志 |
| 重启后重复计数 | 不会发生（游标与数据同事务）——若见到请查是否误用了不同 `--dir`（等于新库） | 固定同一数据目录 |
| Prometheus 计数器比预期小 | 计数器进程级、重启清零 | 用 offset gauge / COUNT 断言跨重启状态 |
| 403/401 | 开了 `--auth` 未带凭证 | curl 加 `-u user:pass` |

## 深入

- [API 速查 §6D Kafka 流式摄入](../api-reference.md#6d-kafka-流式摄入)——参数/指标/边界速查；
- [configuration.md](../configuration.md)——`--stream-kafka` / `--reasoning`（摄入批内推理物化 hook）参数；
- `scripts/by-stream-e2e.sh`（仓内）——本文 W1~W4 验证矩阵的官方 e2e harness，可一键复演；
- [Apache Kafka 文档](https://kafka.apache.org/documentation/)——KRaft 配置与 console producer/tools；
- [quickstart.md](../quickstart.md)——rena 基础读写（GSP/SPARQL）入门。
