# 用 Event Calculus 追踪事件效应与 fluent 成立区间

> 结果预览：把「谁在什么时候做了什么、世界状态随之如何变化」建模为事件与
> fluent 声明，rena 自动物化每个状态命题的成立区间——你可以问「时刻 t 某状态
> 是否成立」（`rena:holdsAt`，区间二分 O(log k)）、「两个事件谁先谁后」
> （`rena:happenedBefore`），或直接拉出完整区间表
> （`GET /dataset/{ds}/ec/intervals`）。
> 适用版本：**v0.10.5**。
> 深入链接：[api-reference §2A](../api-reference.md#2a-扩展函数property-function与时态自演化查询)
> · [统一 API 网关标准](../../02-design/api/rena-api-standard.md)（Event Calculus 时态推理段）
> · [RDF 1.1 Turtle](https://www.w3.org/TR/turtle/) · [SPARQL 1.1 Query](https://www.w3.org/TR/sparql11-query/)。

## 你将构建/达成

- 一座「虚拟城市」的时态知识图：城灯断电/重启、角色上下楼、封印破碎/重加护——
  三种典型 fluent 形态（初始成立、多次开合、开区间收尾）各占其一；
- 用 `ec:` 词汇声明事件与效应，装载后**零物化步骤**——引擎在查询期自动构建
  区间索引；
- 四类查询全部跑通：时刻判定、事件时序、区间相交、区间列举（含 s/p/v/graph
  过滤）；
- 验证写后缓存世代刷新行为（含「同数量事件替换」同样触发失效重建）。

## 前置

- rena **v0.10.5** 服务在跑（`rena serve --port 3099`，dataset 缺省
  `default`；内存引擎即可，示例不依赖落盘）；
- `curl` 与一个文本编辑器；
- 理解 RDF 三元组与 SPARQL FILTER 基本语法即可——EC 词汇只有 7 个谓语。

## 逐步实操

### 1. 准备事件与 fluent 声明

EC 建模只需要两类东西：**fluent**（一个状态命题 = 主体 + 谓语 + 值三元组，
用 `ec:fluentOf` / `ec:prop` / `ec:value` 三谓语声明）和**事件**
（`ec:happensAt` 挂时间，`ec:initiates` / `ec:terminates` 挂效应）。
词汇命名空间固定为 `https://rena.dev/ec#`。

写入 `city-events.ttl`：

```turtle
@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix city: <http://example.org/city#> .

# —— fluent 声明（引用节点形态；也可用内联 bnode 快照，见「边界」节） ——
city:f-lamp-on ec:fluentOf city:lamp  ; ec:prop city:power     ; ec:value city:on .
city:f-pei-2f  ec:fluentOf city:pei   ; ec:prop city:locatedAt ; ec:value city:inn-2f .
city:f-seal    ec:fluentOf city:seal  ; ec:prop city:state     ; ec:value city:warded .

# —— 城灯：initially（初始即亮——宾语任意，语义在主语位）+ 断电/重启/再断电 ——
city:f-lamp-on ec:initially "2026-01-01T00:00:00Z"^^xsd:dateTime .
city:e-blackout ec:happensAt "2026-01-01T01:00:00Z"^^xsd:dateTime ; ec:terminates city:f-lamp-on .
city:e-repower  ec:happensAt "2026-01-01T02:00:00Z"^^xsd:dateTime ; ec:initiates city:f-lamp-on .
city:e-again    ec:happensAt "2026-01-01T03:00:00Z"^^xsd:dateTime ; ec:terminates city:f-lamp-on .

# —— 裴澈：上二楼/下二楼/再上/最终离开（两个闭区间） ——
city:e-pei-up   ec:happensAt "2026-01-01T04:00:00Z"^^xsd:dateTime ; ec:initiates city:f-pei-2f .
city:e-pei-down ec:happensAt "2026-01-01T05:00:00Z"^^xsd:dateTime ; ec:terminates city:f-pei-2f .
city:e-pei-up2  ec:happensAt "2026-01-01T06:00:00Z"^^xsd:dateTime ; ec:initiates city:f-pei-2f .
city:e-pei-out  ec:happensAt "2026-01-01T10:00:00Z"^^xsd:dateTime ; ec:terminates city:f-pei-2f .

# —— 封印：加护/破碎/重新加护（最后一个区间无终事件 → 开区间 +∞） ——
city:e-ward   ec:happensAt "2026-01-01T07:00:00Z"^^xsd:dateTime ; ec:initiates city:f-seal .
city:e-break  ec:happensAt "2026-01-01T08:00:00Z"^^xsd:dateTime ; ec:terminates city:f-seal .
city:e-reward ec:happensAt "2026-01-01T09:00:00Z"^^xsd:dateTime ; ec:initiates city:f-seal .
```

### 2. 装载到默认图

三个 SPARQL 函数的 EC 索引**恒绑定默认图**（`?union-default-graph` 开启时
也不例外）。用 GSP 写入默认图：

```bash
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/data?default' \
  -H 'Content-Type: text/turtle' \
  --data-binary @city-events.ttl
# → 200（默认图恒 200）
```

### 3. 时刻判定：`rena:holdsAt(?s, ?prop, ?val, ?t)`

标量函数，放在 FILTER 位使用。问「01:30 城灯还亮吗」：

```bash
curl -s -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ASK { FILTER(rena:holdsAt(<http://example.org/city#lamp>,
  <http://example.org/city#power>, <http://example.org/city#on>,
  "2026-01-01T01:30:00Z"^^xsd:dateTime)) }'
# → {"boolean":false}（01:00 断电后、02:00 重启前——半开区间 [02:00,03:00) 尚未开始）
```

配合 BGP 找出「此刻在二楼的所有角色」这类模式（函数与符号条件混用）：

```sparql
PREFIX rena:  <https://rena.dev/fn#>
PREFIX city:  <http://example.org/city#>
PREFIX xsd:   <http://www.w3.org/2001/XMLSchema#>
SELECT ?who WHERE {
  ?who a city:Character .
  FILTER(rena:holdsAt(?who, city:locatedAt, city:inn-2f,
        "2026-01-01T06:30:00Z"^^xsd:dateTime))
}
```

（运行前可补一条 `city:pei a city:Character .` 到图里；t=06:30 → 裴澈在
[06:00,10:00) 区间内，命中。）

### 4. 事件时序与区间相交：`rena:happenedBefore` / `rena:intervalOverlap`

```bash
# 「断电先于重启吗」——严格 t1 < t2，等值 = false
curl -s -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#>
ASK { FILTER(rena:happenedBefore(<http://example.org/city#e-blackout>,
  <http://example.org/city#e-repower>)) }'
# → {"boolean":true}

# 两个窗口期是否重叠：城灯亮窗 [02:00,03:00) 与某巡逻窗 [02:30,04:00)
curl -s -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ASK { FILTER(rena:intervalOverlap(
  "2026-01-01T02:00:00Z"^^xsd:dateTime, "2026-01-01T03:00:00Z"^^xsd:dateTime,
  "2026-01-01T02:30:00Z"^^xsd:dateTime, "2026-01-01T04:00:00Z"^^xsd:dateTime)) }'
# → {"boolean":true}
```

`rena:intervalOverlap` 是半开区间纯函数（判定 `s1 < e2 && s2 < e1`）——
**相接不重叠**：`[02:00,03:00)` 与 `[03:00,04:00)` 返回 false。

### 5. 区间列举：`GET /dataset/{ds}/ec/intervals`

拉全量或按命题分量过滤（`s`/`p`/`v` 均为可选 IRI 精确匹配）：

```bash
# 全量（默认图）
curl -s 'http://127.0.0.1:3099/dataset/default/ec/intervals'
# → {"fluents":[ …三条 fluent… ]}（3 条）

# 按主体过滤：城灯
curl -s -G 'http://127.0.0.1:3099/dataset/default/ec/intervals' \
  --data-urlencode 's=http://example.org/city#lamp'
```

城灯的响应（initially 起点以 `null` 呈现；闭区间两端都是词法串）：

```json
{ "fluents": [ {
    "s": "http://example.org/city#lamp",
    "p": "http://example.org/city#power",
    "v": "http://example.org/city#on",
    "intervals": [ [null, "2026-01-01T01:00:00Z"],
                    ["2026-01-01T02:00:00Z", "2026-01-01T03:00:00Z"] ] } ] }
```

按谓语/宾语值过滤同理（`?p=` / `?v=`）；未命中的过滤返回 200 + 空
`fluents` 数组。如果事件声明放在命名图里，用 `?graph=` 指定该图：

```bash
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/data?graph=urn:demo:ec:g1' \
  -H 'Content-Type: text/turtle' --data-binary @another-events.ttl   # → 201
curl -s 'http://127.0.0.1:3099/dataset/default/ec/intervals?graph=urn:demo:ec:g1'
```

### 6. 写后缓存世代刷新（含同数量替换）

EC 索引跨查询缓存、写后世代对齐。先查询建立缓存，再改事件时间验证刷新：

```bash
# 封印在 2030 年仍加护（开区间恒成立）——首查构建缓存
curl -s -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ASK { FILTER(rena:holdsAt(<http://example.org/city#seal>,
  <http://example.org/city#state>, <http://example.org/city#warded>,
  "2030-01-01T00:00:00Z"^^xsd:dateTime)) }'
# → {"boolean":true}

# 一删一增改事件时间（重加护事件 09:00 → 09:30）——happensAt 总数不变，缓存仍会立即失效并重建
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ec: <https://rena.dev/ec#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
DELETE { <http://example.org/city#e-reward> ec:happensAt ?t }
INSERT { <http://example.org/city#e-reward> ec:happensAt "2026-01-01T09:30:00Z"^^xsd:dateTime }
WHERE { <http://example.org/city#e-reward> ec:happensAt ?t }'
# → 204；此后 09:15 查 holdsAt 应为 false、09:35 应为 true（第二区间起点已 09:00→09:30）
```

只改 fluent 的 `ec:value`（不动任何 happensAt）同样触发失效——过滤
`?v=` 旧值立刻空、新值立刻可见。

## 验证（精确断言式）

对步骤 1 的语料，以下断言应全部成立：

| 查询 | 断言 |
|---|---|
| `holdsAt(lamp, power, on, 00:30)` | `true`（initially 期灯亮） |
| `holdsAt(lamp, power, on, 01:00)` | `false`（断电瞬时已灭——区间终点不含） |
| `holdsAt(lamp, power, on, 02:00)` | `true`（重启瞬时已亮——区间起点含） |
| `holdsAt(lamp, power, on, 03:30)` | `false` |
| `holdsAt(pei, locatedAt, inn-2f, 04:00)` / `(05:00)` | `true` / `false` |
| `holdsAt(seal, state, warded, 08:00)` | `false`（破碎瞬时失去加护） |
| `holdsAt(seal, state, warded, 9999-12-31T00:00:00Z)` | `true`（开区间恒成立） |
| `happenedBefore(e-ward, e-break)` | `true` |
| `intervals?s=…#seal` | `intervals == [["07:00","08:00"],["09:00",null]]` |
| `intervals?p=…#locatedAt` | 恰 1 条 fluent（power/state 被排除） |
| `GET /dataset/missing/ec/intervals` | HTTP 404 |

## 边界与排障

- **时间类型**：支持 `xsd:dateTime`（无时区按 UTC）、`xsd:integer`、
  `xsd:decimal`（数值叙事轴——章节号、回合数等；按数值序而非字符串序排序，
  `"10"^^xsd:integer > "2"^^xsd:integer`）。其他 datatype / 带语言标签的时间
  字面量 → 构建期 fail-closed，500 响应体精确指认（如
  `不支持的时间 datatype`）。同一轴内混用 dateTime 与数值没有意义——
  各 fluent 独立配对，跨类型不比较。
- **建模铁律（违反即 500 指认）**：事件必须有且仅有一个 `ec:happensAt`
  （缺失/多个都是错误）；被 `ec:initiates`/`ec:terminates` 引用的 fluent
  三谓语（`fluentOf`/`prop`/`value`）必须齐全；事件声明形态与预物化区间
  实体形态（`ec:holdsFrom`/`ec:holdsTo`）不得混装。
- **半开区间语义**：`[start, end)`——起点含、终点不含；同刻 initiates +
  terminates 同 fluent 时 **terminates 优先**（该瞬时不成立）；active 状态下
  重复 initiates 是 no-op；同刻多事件输入序无关（确定性物化）。
- **未声明 fluent ≠ 错误**：`holdsAt` 对从未声明的命题返回 `false`（不是报错）；
  真正的形态错误（参数个数、时间词法）才是表达式错误——FILTER 位按 SPARQL
  错误语义弃行，BIND 位变量 unbound，不静默当 false。
- **首查构建成本**：索引查询期构建 + 跨查询缓存，大批量事件图的**第一次**
  EC 查询会承担全量配对成本，之后命中缓存。写操作后缓存世代失效、下次查询
  重建——「同数量替换」（如一删一增 `happensAt`、只改 `value`）同样正确触发失效。
- **函数索引只看默认图**：三函数走默认图；命名图数据请用 `/ec/intervals?graph=`
  或预先并入默认图。union 视图（`--union-default-graph`）不改变这一绑定。
- **ACL 部署注记**：`/ec/intervals` 属 Read 档；
  启用 `--acl-file` 时，具备对应数据集读取权限的身份可访问，未授权身份仍被拒绝。
  三函数也可经 `/dataset/{ds}/query`（Read 档）使用。详见 [security-multitenant](security-multitenant.md)。
- **fluent 两种声明形态**：引用节点（本例）与内联 bnode 快照
  （`ec:initiates [ ec:fluentOf … ; ec:prop … ; ec:value … ]`）等价；多个事件
  引用同一个 bnode 标签 = 同一 fluent。
- **不做面**（后续版本）：scenario 假设分析、weak/strong initiates 区分、
  区间增量物化。区间「物化成图」目前是库面通道
  （rena-owl `EventCalculus::to_quads`，输出 `ec:holdsFrom`/`ec:holdsTo`
  区间实体），HTTP 面以 `/ec/intervals` 列举为准。

## 深入

- 扩展函数表与 EC 端点速查：[api-reference §2A](../api-reference.md#2a-扩展函数property-function与时态自演化查询)；
- 端点契约（auth/错误码/接口规范）：
  [统一 API 网关标准](../../02-design/api/rena-api-standard.md)；
- 服务参数（端口/存储/护栏）：[configuration.md](../configuration.md)；
- 相关 howto：自演化置信度与时态区间（`rena:bestCandidate` +
  `oag:validFrom/validUntil`）见 api-reference §2A；多租户安全装配见
  [security-multitenant](security-multitenant.md)。
