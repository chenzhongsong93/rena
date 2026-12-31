# 标准符合性（Standards & Conformance）

> rena 的核心承诺：**标准兼容第一**——任意标准 SPARQL / SHACL / RDF 客户端可经 `rena.compat.fuseki` 直连，同时通过 `rena-api/1` 与 `rena-plugin/1` 提供面向 AI Agent 与因果决策应用的标准化开放接口。
> 本页每个数字与状态均对齐 W3C `2026-11-28` 核验基线（钉版测试集 `w3c/rdf-tests@3cbb83bd`、`w3c/data-shapes@b59a977a`、`w3c/json-ld-api@fd4f7eb4`），可在仓内直接复演。
> 适用版本：**v0.12.0**（沿袭 `v0.11.0` `fmt v8` 冷热分层存储、向量化与 OLAP CBO 优化、`bulk-load v8` 与 W3C 2026-11 对齐基线，在 `0.12.0` 合入 Living Ontology L2 统一演化内核、`D2-B` `rmeta.ttl` v2 `36` 词项净身、亿级 `bulk-load v8` 冲刺与冷缓存 2-bit CLOCK 调优，并完成本轮 `--release` 定向 W3C 1.2 + `stratify` 零回归复核）。

## W3C 标准（2026-11-28 基线）

| 标准族 | 官方 TR 出处与状态 / 日期 | rena 实现口径 | 实测通过率 / 门禁 |
|---|---|---|---|
| **RDF 1.2 核心与语义** | [rdf12-concepts](https://www.w3.org/TR/rdf12-concepts/)（CRD `2026-11-16`）<br>[rdf12-semantics](https://www.w3.org/TR/rdf12-semantics/)（CRD `2026-09-24`）<br>[rdf12-schema](https://www.w3.org/TR/rdf12-schema/)（WD `2026-11-23`） | 唯一三元组/四元组逻辑模型（`EncodedTerm` 40B + `TripleTerm` 外置表 + `BaseDir` `ltr`/`rtl`）；`rdf:reifies`、`rdfs:Proposition` 与 Simple/RDF/RDFS 蕴涵全支持 | `rdf-semantics` **29/29（100%，零豁免）** |
| **RDF 1.2 文本与图语法** | [rdf12-turtle](https://www.w3.org/TR/rdf12-turtle/) / [rdf12-trig](https://www.w3.org/TR/rdf12-trig/) / [rdf12-n-triples](https://www.w3.org/TR/rdf12-n-triples/) / [rdf12-n-quads](https://www.w3.org/TR/rdf12-n-quads/)（WD `2026-10-25`–`2026-11-26`） | NT/TriG/Turtle/N-Quads Star 解析与序列化全齐（`NTriplesStarSerializer`、`TriGStarSerializer`、`TurtleStarParser`/`Serializer`、`NQuadsStarParser`/`Serializer`）；支持 `<< >>`、`<<( )>>`、`{| |}`、`~`、`@lang--dir`、`VERSION` 与 `; version=1.1\|1.2\|1.2-basic` 协商 | RDF 1.2 九子套件 **351/351（100%，零豁免）**（含 c14n `41+41`）；RDF 1.1 七面门禁同步通过 |
| **RDF/XML 1.2** | [rdf12-xml](https://www.w3.org/TR/rdf12-xml/)（WD `2026-11`）<br>基线：[rdf11-xml](https://www.w3.org/TR/rdf11-xml/)（REC `2014-02-25`） | `RdfXmlParser` / `RdfXmlSerializer` 完整支持 `rdf:parseType="Triple"`、`its:dir`、`its:version="2.0"` 与 `rdf:annotation`/`rdf:annotationNodeID`；`1.1` 零退化 | `rdfxml12 eval` **31/31（100%，零豁免）**（纳入 RDF 1.2 九面 `351/351`） |
| **JSON-LD 1.1 & RDF-Canon 1.0** | [json-ld11](https://www.w3.org/TR/json-ld11/) / [json-ld11-api](https://www.w3.org/TR/json-ld11-api/)（REC `2020-07-16`）<br>[rdf-canon](https://www.w3.org/TR/rdf-canon/)（REC `2024-05-21`） | `JsonLdParser` / `JsonLdSerializer` 原生支持 `@direction`（`i18n` 数据类型双向转换）；JSON-LD 1.1 遇 triple term 按协议返回 `406`；RDF 1.2 c14n 词法规范输出 | JSON-LD `@direction` **`#tdi01..#tdi13` 全过**；RDF 1.2 c14n **`41+41` 全过** |
| **SPARQL 1.2 Query & Update** | [sparql12-query](https://www.w3.org/TR/sparql12-query/)（WD `2026-11-19`）<br>[sparql12-update](https://www.w3.org/TR/sparql12-update/)（WD `2026-11-25`）<br>[sparql12-federated-query](https://www.w3.org/TR/sparql12-federated-query/)（WD `2026-04-09`）<br>[sparql12-entailment](https://www.w3.org/TR/sparql12-entailment/)（WD）<br>基线：[sparql11-query](https://www.w3.org/TR/sparql11-query/) / [-update](https://www.w3.org/TR/sparql11-update/)（REC `2013-03-21`） | `SparqlVersionProfile`（`1.1` / `1.2` / `1.2-basic`）与 `VERSION` 声明联动；`lang-basedir` 大小写无关匹配与完整 dir 函族；triple term/reification 求值；`INSERT DATA` ground `<< s p o >>` 展开为 `rdf:reifies`；`LOAD` 1.2 Star 解析；联邦 `SERVICE`（SSRF 白名单 + `VALUES` 下推 + SPARQL JSON `triple`/`its:dir` 解码） | **SPARQL 1.2 251/251（100%，零豁免）**（CI 停线 `raw ≥ 95% + 豁免 == 0`）；SPARQL 1.1 保持 `raw ≥ 90%` 且 `adj ≥ 95%` |
| **SPARQL 1.2 Protocol / GSP / SD** | [sparql12-protocol](https://www.w3.org/TR/sparql12-protocol/)（WD `2026-11-20`）<br>[sparql12-graph-store-protocol](https://www.w3.org/TR/sparql12-graph-store-protocol/)（WD `2026-11-19`）<br>[sparql12-service-description](https://www.w3.org/TR/sparql12-service-description/)（WD `2026-11-18`） | `GET /sparql\|query` 无 `query` 参数返回 Service Description + `GET /service-description` + `Link: rel="service-desc"`；`using-graph-uri` / `using-named-graph-uri` 协议选图；GSP `HEAD /data`、缺失具名图 `404`、单事务原子 `PUT`；`; version=` 媒体参数协商（不兼容降级返 `406`） | 真实客户端回放 + 协议契约校验 |
| **SPARQL 1.2 结果格式** | [sparql12-results-json](https://www.w3.org/TR/sparql12-results-json/) / [-xml](https://www.w3.org/TR/sparql12-results-xml/) / [-csv-tsv](https://www.w3.org/TR/sparql12-results-csv-tsv/)（WD `2026-11-19`） | JSON（递归 `triple` + `its:dir`）、XML（SRX `its:version="2.0"` + `<triple>`）、CSV（W3C 裸串输出：不含 `<...>` / `@lang` / `^^<dt>`，triple term 回退 TSV 词法）、TSV（完整词法与 `<<( )>>`）四出口；SPARQL 1.1 `csv-tsv-res` 已启用计分 | SPARQL 1.1 `csv-tsv-res` 纳入计分；Accept 协商先于执行，`q=0`/不可接受返 `406` |
| **SHACL 1.2 校验与推理规则** | [shacl12-core](https://www.w3.org/TR/shacl12-core/)（WD `2026-11-26`）<br>[shacl12-node-expr](https://www.w3.org/TR/shacl12-node-expr/)（WD `2026-11-16`）<br>[shacl12-sparql](https://www.w3.org/TR/shacl12-sparql/)（WD `2026-11-19`）<br>[shacl12-inference-rules](https://www.w3.org/TR/shacl12-inference-rules/)（WD `2026-11-23`）<br>基线：[shacl](https://www.w3.org/TR/shacl/)（REC `2017-07-20`） | Core 全组件 + Shape 级 `sh:condition` + 语句级注解 `{| |}`；NodeExpr（`shnex` + `shnex-sparql`）；SHACL-SPARQL（pre-binding + `$shapesGraph`）；Inference Rules（`sh:TripleRule`、`sh:SPARQLRule`、`sh:SPARQLRuleTemplate`、`sh:baseGraph`、`sh:RuleSet`/`sh:hasRule`/`sh:includesRuleSet`、`sh:ruleProcessor`、`sh:expectedPredicate`）；HTTP `/shacl` 按 `q` 值协商 | **SHACL 1.2 605/605（100%，零豁免）**（`core 173 + inference-rules 48 + node-expr 284 + sparql 100`）；**SHACL 1.1 120/120**（`adj ≥ 90%`） |
| **SPARQL 1.2 RL（原 `shacl12-rules`）** | [sparql12-rl](https://www.w3.org/TR/sparql12-rl/)（WD `2026-11-26`，原 `shacl12-rules` 已正式更名并轨） | `NOT GROUND` / `WHERE GROUND`、`GROUP` 聚合（`COUNT`/`MIN`/`MAX`/`SUM` 与空组语义）、`inScope` + `inUse` 安全检查（含 triple term 变量安全）与 `GROUP` closed 依赖边分层；HTTP 规则集管理支持媒体类型 `application/sparql-rl`（与 JSON 兼容） | **SPARQL 1.2 RL 367/367（100%，零豁免）**（`syntax 212 + wellformed 59 + stratification 21 + eval 75`，CI 停线 `raw ≥ 95% + 豁免 == 0`） |
| **OWL 2（RL / EL / QL）** | [w3.org/TR/owl2-profiles](https://www.w3.org/TR/owl2-profiles/)（REC `2012-12-11`） | OWL RL（78 规则前向物化 + DRed 删除级联 + 证明链）、OWL EL（补全规则物化）、OWL QL（`PerfectRef` 查询重写）；支持 OWL/XML 与 Manchester 语法导入 | 与 Jena 6.1.0 OWLMini 闭包差分对齐（`only_r=0 / only_j=0`） |

> OWL 2 DL 完整推理属于 P4 按需立项评估范围，未覆盖完整 DL 判定过程——如实标注，不以 RL/EL/QL 冒充全 OWL 2 DL。
>
> **聚合统计口径说明**：上表所列 `RDF 1.2 351/351`、`rdf-semantics 29/29`、`SPARQL 1.2 251/251`、`SHACL 1.2 605/605`、`SHACL 1.1 120/120` 与 `SPARQL 1.2 RL 367/367` 的最近一次全量 `--ignored` 基线实测锚点为 **`v0.10.4`（`2026-12-08`）**（`cargo test --workspace` **361 套 `2,310 passed / 0 failed / 33 ignored`**，`cargo test --workspace --release -- --ignored`（跳过需外置容器/长时模糊/付费测试）**361 套 `24 passed / 0 failed / 0 ignored`**，RDF 1.1 7 面抽样 `adj 100.0%`、SPARQL 1.1 `527/531` raw `99.25%`、SHACL 1.1 `120/120`，四套 W3C 1.2 全为 100% / 零豁免）；`v0.10.5` 发布已复核 `cargo test --workspace`（336 集成/单元套 + 25 doc-test 套共 `2,326 passed / 0 failed / 33 ignored`）及 `formal-release` `25/25 PASS`；**`v0.11.0`（`#208` Stage 1）已完成全部 8 套 W3C 1.1/1.2 + SRL 1.2 `--release` 符合性测试二进制零回归复核（`9 passed / 0 failed`，含非 ignored `w3c_rdfsem12_suite` `1/1`、`SPARQL 1.1 527/531`、`SPARQL 1.2 251/251`、`SHACL 1.2 605/605`、`SRL 1.2 367/367`）**；**`v0.12.0`（`#229` Stage 1）已在 `--release --locked` 下复核 5 套独立符合性测试二进制零回归（`w3c_rdf12_suite` `1/1`、`w3c_rdfsem12_suite` `1/1`、`w3c_sparql12_suite` `1/1`、`w3c_shacl12_suite` `1/1`、`stratify` `16 passed / 0 failed / 1 ignored`）**，具体门禁明细与发版说明见仓库根级 `CHANGELOG.md`。

---

## W3C 标准成熟度与预计正式化（REC）复核窗口

> 截至 `2026-11-28` 经 W3C 官方 API 与活跃工作组 Charter 核验：1.2 全家族规范仍处于草案（CRD / WD / Draft Note）演进期，尚未发布正式 Recommendation（REC）。各工作组现行状态与 Rena 复核窗口如下（基于 W3C 官方工作组 Charter 与 TR 基线核验）：

| 工作组与 Charter 窗口 | 当前正式版 REC 基线 | 现行草案（截至 `2026-11-28`） | 预计正式化节奏与 Rena 复核窗口 |
|---|---|---|---|
| **RDF & SPARQL WG**<br>Charter `2025-05-01`–`2027-04-30`（[Charter](https://www.w3.org/2025/04/rdf-star-wg-charter.html)） | RDF 1.1（`2014-02-25`）<br>SPARQL 1.1（`2013-03-21`）<br>RDF-Canon 1.0（`2024-05-21`） | **CRD**：`rdf12-concepts`（`2026-11-16`）、`rdf12-semantics`（`2026-09-24`）；<br>**WD**：RDF 1.2 六语法（`2026-10-25`–`11-26`）与 SPARQL 1.2 全十规范（`2026-04-09`–`11-25`）；<br>**Draft Note**：`rdf12-interop`（`07-23`）、`rdf12-primer`（`11-19`）、`rdf12-new`/`sparql12-new`（`07-14`） | 原目标已顺延；结合现行 CRD/WD 节奏预计 **`2027 Q1`** 锁定全套 CR、**`2027-04` 前后**发布 REC。设 **`2027-02`**（`2027 Q1` CR 前核对）与 **`2027-05`**（`2027 Q2` REC 刷新）两次正式复核 |
| **Data Shapes WG**<br>Charter `2024-12-16`–`2026-12-31`（[Charter](https://www.w3.org/2024/12/data-shapes.html)） | SHACL 1.0（`2017-07-20`） | 7 份 1.2 规范均仍处 **WD**：`shacl12-core`（`11-26`）、`sparql12-rl`（`11-26`）、`shacl12-profiling`（`11-25`）、`shacl12-inference-rules`（`11-23`）、`shacl12-ui`（`11-20`）、`shacl12-sparql`（`11-19`）、`shacl12-node-expr`（`11-16`） | **延期预警**：距 Charter 截止仅 1 个月而全族仍为 WD（CR 前须 3 个月水平审阅 + 双独立实现报告），预计 `2026-12` 申请 Charter 延期。设 **`2027-01`** 复查延期、**`2027 Q2–Q4`** 跟进 CR/REC |
| **JSON-LD WG**<br>Charter `2026-01-06`–`2028-01-31`（[Charter](https://www.w3.org/2026/01/json-ld-wg-charter.html)） | JSON-LD 1.1 / API / Framing（`2020-07-16`） | **WD**：[yaml-ld-10](https://www.w3.org/TR/yaml-ld-10/)（`2026-10-24`）、[cbor-ld-10](https://www.w3.org/TR/cbor-ld-10/)（`2026-11-09`）；<br>**ED**：`JSON-LD 1.2` / API / Framing（对齐 RDF 1.2 triple terms 与方向字面量） | Charter 预期路线：**YAML-LD 1.0 & CBOR-LD 1.0 `2027 Q1` REC**；**JSON-LD 1.2 家族 `2027 Q3` CR → `2027 Q4` REC** |
| **本体与相邻稳定 REC 域** | **OWL 2**（`2012-12-11`，无 OWL 3 WG）<br>**RDFa Core 1.1**（`2015-03-17`）<br>**DCAT 3**（`2024-08-22`）<br>**VC 2.0 / DI**（`2025-05-15`；JOSE-COSE `2026-10-13`）<br>**DID 1.0**（`2022-07-19`） | DXWG（至 `2028-04-27`）：`dx-prof-1.0` / `dx-prof-conneg`（WD `2026-11`）；LWS WG（至 `2027-01-08`）：`lws10-core`（WD `11-23`）；DID WG（至 `2028-11-16`）：`did-1.1`（CR Snapshot `2026-03-05`）、`did-resolution-1.0`（CRD `11-27`） | 稳定跟踪，不阻塞 `0.10.x`；LWS / DX-PROF / DID-VC 随 v2/v3 按需接入 |

**季度复核节奏**：`2027-01`（复核 Data Shapes WG Charter 延期与 `sparql12-rl` 语法修订）→ `2027 Q1` / `2027-02`（跟进 YAML-LD/CBOR-LD REC 与 RDF/SPARQL 1.2 CR）→ `2027 Q2` / `2027-05`（RDF/SPARQL 1.2 预期 REC 转正、SHACL 1.2 CR 跟进）→ `2027 Q4`（JSON-LD 1.2 家族 REC 消除 JSON-LD triple term `406` 缺口）。

---

## 新兴标准与生态占位清单

- **体系演进明确判断**：W3C **无 “OWL 3” 工作组**，也**不存在替代 RDF 的新 W3C 数据模型**；OWL 2 仍是唯一正式本体推荐标准，规则与声明式推理演进已收敛至 `SHACL 1.2 Inference Rules` + `SPARQL 1.2 RL`。W3C 之外的国际属性图查询标准 **ISO/IEC 39075（GQL，2024-04）** 与 RDF/SPARQL 为互补关系（RDF 1.2 Triple Terms 的设计动机之一正是桥接边属性互操作）；Rena 严守唯一 RDF 逻辑模型红线，仅在远期评估期保留 GQL/LPG ↔ RDF 词汇与数据类型映射互操作占位。
- **已登记生态占位清单**：

| 标准 / 协议 | 官方 TR / 状态（`2026-11-28`） | Rena 架构与协议占位 |
|---|---|---|
| **YAML-LD 1.0** | [yaml-ld-10](https://www.w3.org/TR/yaml-ld-10/)（WD `2026-10-24`，预计 `2027 Q1` REC） | 面向人类可读配置/IaC/文档的 YAML 链表征序列化，`rena-rdf` 与协议协商预留 `application/ld+yaml` 第 8 格式扩展槽位 |
| **CBOR-LD 1.0** | [cbor-ld-10](https://www.w3.org/TR/cbor-ld-10/)（WD `2026-11-09`，预计 `2027 Q1` REC） | 紧凑可逆二进制 Linked Data 传输格式，预留高压缩比节点同步与边缘/凭证传输槽位 |
| **JSON-LD 1.2** | [JSON-LD WG Charter](https://www.w3.org/2026/01/json-ld-wg-charter.html)（ED，预计 `2027 Q3` CR → `2027 Q4` REC） | 补齐 JSON-LD 对 RDF 1.2 triple terms 与安全模式的原生标准表达（消除当前 JSON-LD 1.1 遇 triple term 须 `406` 拒绝的标准化缺口） |
| **SHACL 1.2 UI & Profiling** | [shacl12-ui](https://www.w3.org/TR/shacl12-ui/)（WD `2026-11-20`）· [shacl12-profiling](https://www.w3.org/TR/shacl12-profiling/)（WD `2026-11-25`） | 对齐约束 Profile 声明与工作台 UI 表单自动渲染演化 |
| **RDF 1.2 Interop** | [rdf12-interop](https://www.w3.org/TR/rdf12-interop/)（Draft Note `2026-07-23`） | Full ↔ Basic（`rdf:PropositionForm`）信息无损可逆转换算法占位 |
| **DX-PROF 1.0 / `dx-prof-conneg`** | [dx-prof-10](https://www.w3.org/TR/dx-prof-10/) · [dx-prof-conneg](https://www.w3.org/TR/dx-prof-conneg/)（WD `2026-11`） | 规范 Profile 协商（与 Rena `?profile=` 物理导出及协议协商契约对齐） |
| **LWS 1.0** | [lws10-core](https://www.w3.org/TR/lws10-core/)（WD `2026-11-23`） | Linked Web Storage 可信存储与数据主权生态接入占位 |
| **VC 2.0/2.1 + DID 1.1** | [vc-data-model-2.0](https://www.w3.org/TR/vc-data-model-2.0/)（REC `2025-05-15`；VC 2.1/JOSE-COSE `2026-10-13`）· [did-1.1](https://www.w3.org/TR/did-1.1/)（CR Snapshot `2026-03-05`）· [rdf-canon](https://www.w3.org/TR/rdf-canon/) | 结合 RDF-Canon 1.0 支撑可验证凭证与可信知识溯源签名场景 |

---

## 1.1 与 1.2 兼容及单内核演进政策

- **W3C 标准态度（向上兼容超集，不下线 1.1）**：W3C RDF 1.2 / SPARQL 1.2 / JSON-LD 1.2 均明文坚持向后兼容——合法的 RDF 1.1 数据即合法的 `RDF 1.2 Basic` 数据，合法的 SPARQL 1.1 查询在 SPARQL 1.2 语义下保持成立，**W3C 并无下线 RDF 1.1 或 SPARQL 1.1 的时间表或强制要求**；不同版本系统互通通过 Conformance Profiles（`Basic` / `Full`）、查询 `VERSION` 指令、HTTP `; version=` 协商与 `rdf12-interop` 编码桥解决。
- **Rena 单一 1.2 内核 + Profile / `; version=` 门控**：存储（`fmt v8`，只读兼容/迁移自 `v4`/`v5`/`v6`/`v7`）、`rena-rdf`、`rena-sparql`、`rena-shacl`、`rena-owl` **全仓只维护一套 1.2 内核实现，严禁为 1.1 与 1.2 拆分两套并行引擎或分叉代数/存储通路**：
  - **1.1 / `1.2-basic` 严格模式**：同一解析器与协商层通过 `Profile` / `SparqlVersionProfile` 与 HTTP `Content-Type` / `Accept` 的 `; version=1.1|1.2|1.2-basic` 门控拒绝 1.2 专属语法或项（满足 W3C 1.1 负语法门禁及客户端版本声明诉求）。
  - **不兼容降级 fail-closed `406`**：结果含 triple term 或 `@lang--dir` 时，若客户端在 `Accept` 声明 `; version=1.1` / `1.2-basic`，或请求 `application/ld+json` 输出 triple term，服务端显式返回 **`406 Not Acceptable`**，严禁静默丢弃三元组项或方向信息；输入端非法 `; version=` 或 `1.2-basic` 携带 triple term 返回 **`400`**。
  - **向后勘误收严**：RDF 1.2 / SPARQL 1.2 对非法类型字面量、显式 `^^rdf:langString`/`^^rdf:dirLangString`、BCP47 子标签长度 `≤8` 与语言大小写无关匹配属标准严格化与勘误对齐，由单内核统一执行。
  - **草案期规则隔离与退线纪律**：`SPARQL 1.2 RL` 仍处 WD，严格隔离在 `rena-owl::srl` 适配边界内随上游测试集演进；标准 1.1 语法解析作为 1.2 真子集**长期永久兼容、不设下线计划**；私有受限契约（如 `?profile=rena-physical-dataset/1`）仅在消费方全部迁至 `/2` 且跨至少一个 Major 版本周期并公告迁移后才可退线。

---

## 平台网关与行业协议规范

| 规范 / 协议 | 出处 | rena 实现口径 |
|---|---|---|
| Rena 统一网关协议（`rena-api/1`） | [统一 API 与 MCP 网关标准](../02-design/api/rena-api-standard.md) | Kubernetes GVR 风格动态发现与 `Tenant -> Dataset -> Branch` 三层路由：原生 `/v1/datasets`、`GET /v1/openapi.json`（OpenAPI 3.1.0）、`ResourceScope::Dataset\|Both` 路径前缀 `/datasets/{dataset}/...`（省略指已注册 `default`，不存在库 Fail-Closed `404`），挂载 `rena.causal.branches`（27 条 HTTP 操作）+ CoW / W3C `PROV-O` 血缘 |
| Rena 插件标准（`rena-plugin/1`） | [Rena 插件架构标准](../02-design/rena-plugin-standard.md) | 轻量化 SPI（`Capability` / `Extension` / `Compat`），统一注册 HTTP 路由与分级 MCP 工具（含 7 枚 `world_*` 黄金原语 + 14 枚 `lo_*` 活态本体工具 + `OagToolsPlugin` 桥接，与 `DEC-016` / `H-5` 主体夹紧） |
| MCP（Model Context Protocol） | [modelcontextprotocol.io](https://modelcontextprotocol.io/) | `rmcp 3.12.0` Streamable HTTP：进程级统一网关 `POST\|GET\|DELETE /mcp` 暴露 **7 枚 `world_*` 黄金原语**（`world_dataset` + 6 枚因果原语）、默认挂载 `rena.lo` 的 **14 枚 `lo_*` 活态本体工具**及可选 OAG 桥接工具；旧兼容路由 `/dataset/{ds}/mcp` 已标弃并携带 RFC `Deprecation` 响应头 |
| WebSocket | [RFC 6455](https://www.rfc-editor.org/rfc/rfc6455) | `/dataset/{ds}/agent/stream` 二进制帧流（magic `0x524E` 大端帧协议） |
| Kafka 协议 | [kafka.apache.org/protocol](https://kafka.apache.org/protocol.html) | 流式摄入（`rskafka`；游标与数据同事务 `exactly-once`；Dockerfile 默认编入 `kafka` feature） |
| Prometheus 指标 | [prometheus.io/docs](https://prometheus.io/docs/instrumentation/exposition_formats/) | `/$/metrics` 文本暴露格式 |
| OpenID 式凭证惯例 | PHC（argon2id [RFC 9106](https://www.rfc-editor.org/rfc/rfc9106)） | `auth-file` 三段 `tenant:user:argon2id-hash` |
| OpenAI 兼容 embeddings | [platform.openai.com](https://platform.openai.com/docs/api-reference/embeddings) | 生产 `HttpEmbeddingProvider` |

## 套件与跑法（数字可复演）

全部 conformance 数字来自仓内 W3C 官方套件 runner（`crates/*/tests/w3c_*`）与停线门禁。运行包含全量原生 `.rq` 语料比对的 `--ignored` 聚合门禁时，需显式注入 `RENA_SPARQL_W3C_ROOT`：

```bash
# 全部 W3C conformance 硬门禁（含 RDF 1.1/1.2、rdf-semantics、SPARQL 1.1/1.2、SHACL 1.1/1.2、SPARQL 1.2 RL）
RENA_SPARQL_W3C_ROOT=tests/conformance/w3c-sparql11 \
  cargo test --workspace --release --no-fail-fast -- --ignored --skip fuzz_mutation --skip owl_mini
```

外部参照差分（Jena 6.1.0 / Fuseki）：

```bash
# OWL Mini 闭包差分（需 docker 在线）
scripts/owl-mini-parity.sh
```

真实端到端门禁：

```bash
scripts/p3-e2e-gate.sh full   # 报告：target/p3-e2e-gate/report.json
```

> 各套件详细构成、跑法与实测基线见仓内 `crates/*/tests/w3c_*`、`tests/conformance/` 与发布说明 `CHANGELOG.md`。
