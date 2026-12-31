# 用 SHACL 校验数据并执行规则

> 结果预览：把约束写成 SHACL shapes 图 POST 到 `/dataset/{ds}/shacl`，rena
> 返回结构化校验报告（`conforms` 布尔 + 每条违例的 `focusNode`/`path`/`severity`/组件
> IRI）；支持 SHACL 1.2 Core 条件形状 `sh:condition`、Node Expressions、SHACL-SPARQL、
> SHACL 1.2 Inference Rules（`sh:TripleRule`、`sh:SPARQLRule`、`sh:SPARQLRuleTemplate`、
> `sh:baseGraph`、`sh:RuleSet`）以及基于 `Accept` `q` 值的报告协商——违例即拦截（HTTP 422 +
> 报告体），合规放行（200）。独立持久化规则集（**SPARQL 1.2 RL**）则由
> `/$/datasets/{ds}/rulesets*` 承载。
> 适用版本：**v0.10.5**（沿袭 `0.10.1` `#100` W3C 2026-11 对齐，并含 `0.10.3` `#107` `sh:parameter` URN 本地名解析修复）。
> 参数命名口径（W3C SHACL §6.2.1）：`sh:SPARQLRuleTemplate` 与自定义 `sh:ConstraintComponent` 参数 `sh:path` 支持 `<urn:x:targetProp>` 等不含 `/`/`#` 的多段 URN（提取末尾最长 `NCName`），单冒号 `<urn:targetProp>` 或非法 SPARQL 变量名将按规范返回 HTTP `400`（`MalformedShape`）。
> 深入链接：[api-reference §5](../api-reference.md#_5-shacl-校验datasetdsshacl)
> · [统一 API 网关标准](../../02-design/api/rena-api-standard.md)
> · W3C 规范：[SHACL 1.0/1.1（REC）](https://www.w3.org/TR/shacl/) ·
> [SHACL 1.2 Core（WD）](https://www.w3.org/TR/shacl12-core/) ·
> [SHACL 1.2 Node Expressions（WD）](https://www.w3.org/TR/shacl12-node-expr/) ·
> [SHACL 1.2 Inference Rules（WD）](https://www.w3.org/TR/shacl12-inference-rules/) ·
> [SPARQL 1.2 RL（WD）](https://www.w3.org/TR/sparql12-rl/) ·
> [RDF 1.2 Turtle（WD）](https://www.w3.org/TR/rdf12-turtle/)。

## 你将构建/达成

- 一份人员数据的完整校验闭环：类约束（`sh:targetClass`）+ 属性约束族
  （`sh:datatype` / `sh:minCount` / `sh:maxCount` / `sh:pattern` /
  `sh:minInclusive`）+ Shape 级 `sh:condition` 条件门控，逐条违例定位到焦点节点与组件 IRI；
- 一条 SHACL-SPARQL 约束（业务规则「名字不得叫 forbidden」）；
- 一组 SHACL 1.2 Inference Rules：`sh:SPARQLRule`、`sh:TripleRule`、
  `sh:SPARQLRuleTemplate`、`GRAPH <urn:graph:base>`（`sh:baseGraph`）与
  `sh:RuleSet`（`sh:hasRule`/`sh:includesRuleSet`）在校验前推理补齐数据——带/不带蕴含声明的对照实验；
- severity 与语句级 `{| sh:deactivated true |}` 注解的用法；
- 报告协商（`?format=turtle|json` 优先与 `Accept` `q` 值协商、`q=0` 返 `406`）与命名图数据校验（`?graph=`）；
- **SPARQL 1.2 RL**（原 `shacl12-rules`）：使用 `NOT GROUND`/`WHERE GROUND`、`GROUP` 聚合与 `application/sparql-rl` 注册并只读评估独立持久化规则集。

## 前置

- rena **v0.10.5** 服务在跑（示例 `rena serve --port 3099`，dataset
  `default`）；
- `curl`；会写 Turtle 与 SPARQL 1.2 RL 规则即可。

## 逐步实操

### 1. 装载待校验数据

SHACL 端点的请求体是 **shapes 图**；被校验的数据已在库里（默认图或命名图）。
先播种一批故意有错的人员数据：

```bash
cat > people.ttl <<'EOF'
@prefix ex: <http://example.org/ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:alice a ex:Person ; ex:name "Alice" ; ex:age 30 ; ex:email "alice@example.org" .
ex:bob   a ex:Person ; ex:name "Bob" , "Bobby" ; ex:age -5 ; ex:email "not-an-email" .
ex:carol a ex:Person .
EOF
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/data?default' \
  -H 'Content-Type: text/turtle' --data-binary @people.ttl
# → 200（默认图恒 200）
```

### 2. 写 shapes 并校验（预期违例）

```bash
cat > shape.ttl <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:PersonShape a sh:NodeShape ;
  sh:targetClass ex:Person ;
  sh:property [
    sh:path ex:name  ; sh:datatype xsd:string ; sh:minCount 1 ; sh:maxCount 1
  ] , [
    sh:path ex:age   ; sh:datatype xsd:integer ; sh:minInclusive 0
  ] , [
    sh:path ex:email ; sh:pattern "^[^@]+@[^@]+\\.[^@]+$"
  ] .
EOF
curl -s -w '\nHTTP %{http_code}\n' -X POST 'http://127.0.0.1:3099/dataset/default/shacl' \
  -H 'Content-Type: text/turtle' --data-binary @shape.ttl
```

响应 **HTTP 422** + 报告体（节选）：

```json
{ "head": { "conforms": false,
    "vars": ["focusNode","resultPath","value","severity","sourceShape",
             "sourceConstraintComponent","message"] },
  "results": { "bindings": [
    { "focusNode": { "type": "uri", "value": "http://example.org/ns#carol" },
      "resultPath": { "type": "uri", "value": "http://example.org/ns#name" },
      "sourceConstraintComponent": { "type": "uri",
        "value": "http://www.w3.org/ns/shacl#MinCountConstraintComponent" } },
    { "focusNode": { "type": "uri", "value": "http://example.org/ns#bob" },
      "resultPath": { "type": "uri", "value": "http://example.org/ns#name" },
      "sourceConstraintComponent": { "type": "uri",
        "value": "http://www.w3.org/ns/shacl#MaxCountConstraintComponent" } },
    { "focusNode": { "type": "uri", "value": "http://example.org/ns#bob" },
      "resultPath": { "type": "uri", "value": "http://example.org/ns#age" },
      "sourceConstraintComponent": { "type": "uri",
        "value": "http://www.w3.org/ns/shacl#MinInclusiveConstraintComponent" } },
    { "focusNode": { "type": "uri", "value": "http://example.org/ns#bob" },
      "resultPath": { "type": "uri", "value": "http://example.org/ns#email" },
      "sourceConstraintComponent": { "type": "uri",
        "value": "http://www.w3.org/ns/shacl#PatternConstraintComponent" } } ] } }
```

`head.conforms` 是 W3C sparql-results+json 之外的扩展键——脚本报错时先看它，
再看 `results.bindings` 逐条定位。

### 3. 修数据 → 合规

```bash
# SPARQL 写是集合语义——INSERT 不覆盖旧值，坏值要先显式删掉
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example.org/ns#>
DELETE DATA { ex:bob ex:name "Bob" , "Bobby" ; ex:age -5 ; ex:email "not-an-email" } ;
INSERT DATA { ex:bob ex:name "Bob" ; ex:age 41 ; ex:email "bob@example.org" .
              ex:carol ex:name "Carol" . }'
# → 204
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/shacl' \
  -H 'Content-Type: text/turtle' --data-binary @shape.ttl -w '\nHTTP %{http_code}\n'
# → HTTP 200，"conforms": true，bindings 为空
```

### 4. 命名图数据 + `Accept` `q` 值协商与 Turtle 报告形态

数据在命名图时用 `?graph=` 指定被校验图；报告形态 = **显式 `?format=turtle|json`
优先，未传 `?format=` 时按 `Accept` 标准 `q` 值降序与特异性协商兜底**（含显式 `q=0` 拒绝返回 `406`）：

```bash
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/data?graph=urn:demo:people-v2' \
  -H 'Content-Type: text/turtle' --data-binary @people-v2.ttl      # → 201

# 方式 A：显式 ?format=turtle 要 Turtle 报告（sh:ValidationReport RDF）
curl -s -X POST \
  'http://127.0.0.1:3099/dataset/default/shacl?graph=urn:demo:people-v2&format=turtle' \
  -H 'Content-Type: text/turtle' --data-binary @shape.ttl
# 违例时同为 422，体为 Turtle（含 sh:ValidationReport / sh:focusNode，
# 多条 sh:message 全量保留）

# 方式 B：通过 Accept q 值协商返回 Turtle（text/turtle 权重 0.9 高于 json 的 0.5）
curl -s -X POST \
  'http://127.0.0.1:3099/dataset/default/shacl?graph=urn:demo:people-v2' \
  -H 'Content-Type: text/turtle' \
  -H 'Accept: text/turtle;q=0.9, application/sparql-results+json;q=0.5' \
  --data-binary @shape.ttl

# 显式 q=0 无可匹配格式 → 406 Not Acceptable（不静默回落默认 JSON）
curl -s -o /dev/null -w '%{http_code}\n' -X POST \
  'http://127.0.0.1:3099/dataset/default/shacl' \
  -H 'Content-Type: text/turtle' \
  -H 'Accept: application/sparql-results+json;q=0, text/turtle;q=0' \
  --data-binary @shape.ttl
# → 406
```

### 5. SHACL-SPARQL 约束：任意 SELECT 表达业务规则

Core 组件不够用时，用 `sh:sparql` 写 SELECT——返回行即违例（预绑定 `$this`
= 焦点节点，`?value` = 违例值）：

```bash
cat > sparql-shape.ttl <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .
ex:NamePolicy a sh:NodeShape ;
  sh:targetClass ex:Person ;
  sh:sparql [
    sh:message "name 不得叫 forbidden" ;
    sh:select """
      PREFIX ex: <http://example.org/ns#>
      SELECT $this ?value
      WHERE { $this ex:name ?value . FILTER(STR(?value) = "forbidden") }
    """ ;
  ] .
EOF
# 数据里有 ex:dave ex:name "forbidden" 时 → 422，报告含
# SPARQLConstraintComponent 与 message 文案；没有则 200
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/shacl' \
  -H 'Content-Type: text/turtle' --data-binary @sparql-shape.ttl
```

约束查询里也可用 `$shapesGraph`（预绑定 `urn:rena:shacl:shapes-graph`）——
但注意生产面不物化该命名图，`GRAPH $shapesGraph { … }` 查询得空集（详见边界节）。

### 5A. Shape 级前置条件：`sh:condition`（SHACL 1.2 Core）

SHACL 1.2 Core 允许在形状（或规则）上挂 `sh:condition`，仅当焦点节点满足全部非停用条件形状时才触发当前形状的约束校验；不满足条件的节点对该形状自动视为合规：

```turtle
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .

ex:USAddressShape a sh:NodeShape ;
  sh:targetClass ex:Address ;
  sh:condition [
    sh:property [ sh:path ex:country ; sh:hasValue "US" ] ;
  ] ;
  sh:property [ sh:path ex:postalCode ; sh:minCount 1 ] .
```

只有 `ex:country "US"` 的地址缺 `ex:postalCode` 时才报违例；非 `"US"` 地址跳过检查。

### 6. SHACL 1.2 Inference Rules：校验前先推理

经典痛点：「被 friend 指向的人自己也至少要有一个 friend」（对称闭包校验），
但 friend 是对称关系、数据只存了单向。在 shapes 图中通过 `sh:entailment`
声明规则蕴含（支持 `sh:RulesEntailment` / `sh:Rules` 执行全图规则，或指向具名
`sh:RuleSet` 经 `sh:hasRule` / `sh:includesRuleSet` 传递收拢规则集）后，rena 在校验前执行规则并将推理三元组经并视图参与校验：

```bash
cat > rules-shape.ttl <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix shnex: <http://www.w3.org/ns/shacl-node-expr#> .
@prefix ex: <http://example.org/ns#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

ex:G a sh:ShapesGraph ;
  sh:entailment ex:MainRuleSet ;
  sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.org/ns#" ] .

ex:MainRuleSet a sh:RuleSet ;
  sh:ruleProcessor sh:SPARQL ;
  sh:hasRule ex:SymRule , ex:BaseSnapshotRule ;
  sh:includesRuleSet ex:ExtraRuleSet .

ex:ExtraRuleSet a sh:RuleSet ;
  sh:ruleProcessor sh:TripleRule ;
  sh:hasRule ex:AgentRule , ex:UnitRule .

ex:FriendShape a sh:NodeShape ;
  sh:targetObjectsOf ex:friend ;
  sh:property [ sh:path ex:friend ; sh:minCount 1 ] .

# 1) sh:SPARQLRule：对称 friend 闭包
ex:SymRule a sh:SPARQLRule ;
  sh:construct """
    CONSTRUCT { ?o ?p ?s . } WHERE { ?p a ex:SymmetricProperty . ?s ?p ?o . }
  """ .

# 2) sh:TripleRule：基于 shnex 节点表达式直接构造派生三元组
ex:AgentRule a sh:TripleRule ;
  sh:subject [ shnex:instancesOf ex:Person ] ;
  sh:predicate rdf:type ;
  sh:object ex:Agent .

# 3) sh:SPARQLRuleTemplate：声明可复用参数化规则模板并实例化
ex:MultiplyTemplate a sh:SPARQLRuleTemplate ;
  rdfs:subClassOf sh:Rule ;
  sh:parameter [ sh:path ex:srcProp ; sh:nodeKind sh:IRI ] ;
  sh:parameter [ sh:path ex:dstProp ; sh:nodeKind sh:IRI ] ;
  sh:parameter [ sh:path ex:factor  ; sh:datatype ( xsd:decimal xsd:integer ) ] ;
  sh:construct """
    CONSTRUCT { $this $dstProp ?res . }
    WHERE { $this $srcProp ?v . BIND(?v * $factor AS ?res) . }
  """ .

ex:UnitRule a ex:MultiplyTemplate ;
  ex:srcProp ex:meters ; ex:dstProp ex:feet ; ex:factor 3.28084 .

# 4) sh:baseGraph（GRAPH <urn:graph:base>）：仅读取原始基图、排除本轮推理派生
ex:BaseSnapshotRule a sh:SPARQLRule ;
  sh:layer 1 ;
  sh:construct """
    CONSTRUCT { ?s ex:wasOriginalPerson true . }
    WHERE { GRAPH <urn:graph:base> { ?s a ex:Person . } }
  """ .
EOF

# 播种：bob→caren 单向 friend + 对称性声明（caren 没有 friend）
curl -s -X POST 'http://127.0.0.1:3099/dataset/default/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example.org/ns#>
INSERT DATA { ex:bob a ex:Person ; ex:friend ex:caren .
              ex:caren a ex:Person .
              ex:friend a ex:SymmetricProperty . }'
# → 204

curl -s -o /dev/null -w '%{http_code}\n' -X POST \
  'http://127.0.0.1:3099/dataset/default/shacl' \
  -H 'Content-Type: text/turtle' --data-binary @rules-shape.ttl
# → 200：规则先推出 caren ex:friend ex:bob → minCount 满足 → conforms
```

**对照实验**：删掉 `sh:entailment ex:MainRuleSet` 那一行再发同样请求 → 规则不执行
（规范：未声明不推理）→ caren 无 friend → **422**。这就是「推理开关在 shapes
图里」的 SHACL 1.2 语义。

规则执行支持 `sh:layer` / `sh:order`（支持小数）控制层序（逐层升序、层内按序，
`sh:runOnce` 单轮执行或 `do-while` 至不动点）；`sh:ruleProcessor` 若声明未知处理器会
fail-closed 返回 `400 MalformedShape`；`sh:expectedPredicate` 可声明层前派生谓语（配合
`sh:defaultValue` 仅在焦点无值时补默认值）。

### 7. severity 与 deactivated

```turtle
# 降级：legacy 约束只警告不拦截
ex:AgeWarn a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:property [
    sh:path ex:age ; sh:minInclusive 18 ;
    sh:severity sh:Warning ;
  ] .

# 停用：RDF 1.2 语句级注解——只关这一条约束，形状其余部分照常
ex:LegacyShape a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:property [ sh:path ex:legacyId ; sh:minCount 1 ] {| sh:deactivated true |} .
```

`{| … |}` 是 RDF 1.2 annotation 语法（rena 的 `/shacl` 装载面原生支持）；
整个形状停用则把 `sh:deactivated true` 写在形状节点上。

### 8. SPARQL 1.2 RL 独立规则集（`NOT GROUND` / `GROUP` / `application/sparql-rl`）

与伴随校验运行、不落盘的 SHACL 1.2 Inference Rules 不同，W3C **SPARQL 1.2 RL**（[sparql12-rl](https://www.w3.org/TR/sparql12-rl/)，原 `shacl12-rules`）是独立于 shapes 图的可持久化声明式规则语言，在 rena 中通过 `/$/datasets/{ds}/rulesets*` 管理与只读评估：

- 规则语法使用 `RULE { ... } WHERE { ... }` 或 `IF { ... } THEN { ... }`；
- 使用 **`NOT GROUND { ... }`** 与 **`WHERE GROUND { ... }`** 显式限定仅匹配基图（已移除旧 `NOT DATA`/`WHERE DATA` 与 `FOR ?v IN <shape>`）；
- 支持 **`GROUP (BY ...)? { ... } [ ?agg := COUNT(*)|SUM(...)|MIN(...)|MAX(...) ]`** 聚合与 `inScope` + `inUse` 变量安全分析（`NOT` 与 `GROUP` 产生 closed 依赖边，不可分层在注册期即返回 `422 stratification_error`）；
- 注册/读取/更新端点直接支持 `Content-Type: application/sparql-rl` 与 `Accept: application/sparql-rl`（也兼容 JSON `{id, srl, description?}`）。

```bash
# 1. 以 application/sparql-rl 纯文本注册 SPARQL 1.2 RL 规则集
curl -s -X POST 'http://127.0.0.1:3099/$/datasets/default/rulesets?id=friend-stats' \
  -H 'Content-Type: application/sparql-rl' \
  --data-binary 'PREFIX ex: <http://example.org/ns#>
RULE { ?s ex:friendCount ?n }
WHERE {
  ?s a ex:Person .
  GROUP BY ?s { ?s ex:friend ?f } [ ?n := COUNT(*) ]
  NOT GROUND { ?s ex:skipStats true }
}'

# 2. 对当前或钉扎快照只读评估并获取 ProofPath（注意 negativeGuards[].groundOnly）
curl -s -X POST 'http://127.0.0.1:3099/$/datasets/default/rulesets/friend-stats/evaluate' \
  -H 'Content-Type: application/json' \
  -d '{"includeProofs":true}'
```

## 验证（精确断言式）

| 检查 | 断言 |
|---|---|
| 步骤 2 首次校验 | HTTP 422；`head.conforms == false`；bindings 恰 4 条（carol 1 + bob 3） |
| 组件 IRI | `MinCountConstraintComponent` / `MaxCountConstraintComponent` / `MinInclusiveConstraintComponent` / `PatternConstraintComponent` 各恰 1 条 |
| 步骤 3 修复后 | HTTP 200；`head.conforms == true`；bindings 空 |
| `?format=yaml` | HTTP 400（format 只认 `turtle` / `json`） |
| `Accept: ...;q=0` 全部拒绝 | HTTP 406（显式 q=0 协商失败不静默返回默认 JSON） |
| `?graph=http://ex/a b` | HTTP 400（graph 须绝对 IRI；`+` 按字面加号不解码为空格） |
| forbidden 数据 + 步骤 5 shapes | 422 且报告体含 `SPARQLConstraintComponent` 与 message 文案 |
| 步骤 5A `sh:condition` 未命中 | 不触发该形状约束，自动视为合规 |
| 步骤 6 带 `sh:entailment` 声明 | HTTP 200 且 conforms=true（规则补齐 friend） |
| 步骤 6 去掉 `sh:entailment` 行 | HTTP 422（caren minCount 违例） |
| 未知 `sh:ruleProcessor` | HTTP 400 MalformedShape（fail-closed） |
| deactivated 约束 | 不产生任何 binding（即使数据全都不满足它） |
| 步骤 8 SPARQL 1.2 RL 不可分层环 | 注册端点返回 HTTP 422 `stratification_error`；`evaluate` 返回 `readOnly: true` 与 `negativeGuards[].groundOnly` |

## 边界与排障

- **状态码与 conforms 的两套口径**：HTTP 状态由 **Violation 级违例**决定
  （422 = 有 `sh:Violation` 级结果）；而报告体 `head.conforms` 按 SHACL 1.2
  默认不允许集判定（`sh:Violation` / `sh:Warning` / `sh:Info` 破坏 conforms，
  `sh:Debug` / `sh:Trace` / 集外自定义 severity 不破坏）。因此「HTTP 200 +
  conforms=false」是可能出现的合法组合——例如只有 Warning 级结果的报告。
- **body 上限**：shapes 图 ≤ 8MB（超限 413）；Content-Type 须为 GSP 装载
  面支持的格式（turtle/N-Triples/N-Quads/TriG/JSON-LD/RDF-XML/RDFa，
  不识别 415）；shapes 解析失败或 MalformedShape（含未知 `sh:ruleProcessor`）→ 400。
- **SPARQL 约束的 lint 拒绝**：约束查询里的 MINUS / VALUES / SERVICE /
  未投影变量的子查询 / 重绑定保留变量形态会被静态 lint 拒绝——此时校验
  整体失败 **500**（不是 conforms=false）。这是 SHACL-SPARQL pre-binding 语义
  的保护，不是 bug。
- **`GRAPH $shapesGraph` 得空集**：`$shapesGraph` 预绑定
  `urn:rena:shacl:shapes-graph`，但生产装配不物化该命名图——想引用 shapes
  图内容请把查询写进约束本身或用常量 IRI。
- **Rules 资源护栏**：规则执行有默认护栏（1 万轮迭代 / 1M 派生三元组），
  超限 500；引擎无 SPARQL 委托装配时按规范 MUST 失败（500，不静默跳过）。
  推理三元组只在**校验视图**里可见（并视图参与校验），对 shapes 图与
  校验后的库不可见、不落盘——需要持久推理走 `--reasoning owl-rl|rdfs`
  写路径物化（[configuration.md](../configuration.md)）。
- **报告截断**：违例条目上限 10_000，超出截断并以 `truncated=true` 标注
  （不静默丢）。
- **JSON 报告的简化点**：多条 `sh:message` 时 JSON 绑定只取首条（Turtle
  形态全量保留）；复合 path 的 `resultPath` 绑定为 canonical 字符串字面量
  而非 IRI。
- **已实现面**：SHACL Core 全组件（含 `sh:condition`）+ Node Expressions +
  SHACL-SPARQL + SHACL 1.2 Inference Rules（`sh:TripleRule`、`sh:SPARQLRule`、
  `sh:SPARQLRuleTemplate`、`sh:baseGraph`、`sh:RuleSet`），Wave A 单库实测
  **SHACL 1.2 605/605**（`core 173 + inference-rules 48 + node-expr 284 + sparql 100`）、
  **SHACL 1.1 120/120**，独立规则语言 **SPARQL 1.2 RL 367/367**——组件清单以
  [SHACL 1.0/1.1 REC](https://www.w3.org/TR/shacl/)、[SHACL 1.2 WD](https://www.w3.org/TR/shacl12-core/)、
  [SHACL 1.2 Inference Rules WD](https://www.w3.org/TR/shacl12-inference-rules/) 与
  [SPARQL 1.2 RL WD](https://www.w3.org/TR/sparql12-rl/) 为准。

## 深入

- 端点速查与实测样例：[api-reference §5](../api-reference.md#_5-shacl-校验datasetdsshacl)；
- 端点契约与错误码参考：[统一 API 网关标准](../../02-design/api/rena-api-standard.md)；
- 在线迁移的 SHACL 门（`/migration` 的 `shapesGraph` 参数，违例 422 零写入）：
  [api-reference §6E](../api-reference.md#6e-版本钉扎--本体版本注册--在线迁移)；
- ACL 部署下 `/shacl` 为 Read 档：[security-multitenant](security-multitenant.md)。
