# 在浏览器/Node 里内嵌 rena 引擎：wasm SDK

> 目标：不部署服务，把完整 rena 查询引擎（SPARQL 1.1/1.2 全量）作为库嵌进网页或 Node 进程——数据与查询都在进程内，零网络往返。适用版本 **v0.10.5**。
> 深入：[rena-wasm crate](../../../crates/rena-wasm/) · [SPARQL 1.1 Query](https://www.w3.org/TR/sparql11-query/)

## 你将构建/达成

Node 脚本或浏览器页面：内存装载 Turtle/N-Triples 数据 → 执行 SPARQL（含属性路径传递闭包）→ 拿到 JSON/Turtle/CSV 等六种出口之一。全流程毫秒级（Store 句柄复用形态，F1 形态 @100k p50 ~1ms——见[性能图](../assets/perf-1m-oltp-embedded.svg)）。

## 前置

- Rust 工具链（构建 wasm 产物）；npm 包 `@rena/engine` 正式发布上线前请按下方命令从源码构建本地 `pkg` 目录；
- wasm32 目标：`rustup target add wasm32-unknown-unknown`。
- Node 侧 `wasm-bindgen` CLI 版本必须与 lockfile 精确同版（0.2.126——版本错位是本仓踩过的第一坑）。

## 逐步实操

### 1. 构建 SDK（full 档，~2.2MB；slim 档 ~1.5MB 不含 json-ld/rdfxml/rdfa 装载）

```bash
cargo build -p rena-wasm --release --target wasm32-unknown-unknown
wasm-bindgen target/wasm32-unknown-unknown/release/rena_wasm.wasm \
  --target nodejs --out-dir crates/rena-wasm/pkg
# slim 档：--no-default-features --features slim（仅 turtle/ntriples/trig/nquads 装载）
```

### 2. Node：装载 → 查询 → 出口

```js
// rena-wasm 出口主形态：query(data, query, result_format)
const { query, select_json } = require("./crates/rena-wasm/pkg/rena_wasm.js");

const data = `PREFIX : <http://example.org/>
:alice :knows :bob . :bob :knows :carol . :carol :name "Carol" .`;

// SELECT → JSON（head.vars + results.bindings，与 HTTP /query 出口同构）
const json = query(data, `PREFIX : <http://example.org/>
SELECT ?name WHERE { :alice :knows+ ?p . ?p :name ?name }`, "json");
console.log(JSON.parse(json)); // → Carol（:knows+ 传递闭包）

// 出口六种：json | xml | csv | tsv | turtle | nt（SELECT/ASK 用前四；RDF 用后二）
const turtle = query(data, `PREFIX : <http://example.org/>
CONSTRUCT { ?a :knows ?b } WHERE { ?a :knows+ ?b }`, "turtle");

// select_json 别名（ASK 松绑出 boolean）
select_json(data, "PREFIX : <http://example.org/> ASK { :alice :knows+ :carol }");
// → {"boolean":true,"head":{}}
```

### 3. 浏览器：`--target web` 档 + 零依赖验收页

```bash
wasm-bindgen target/wasm32-unknown-unknown/release/rena_wasm.wasm \
  --target web --out-dir crates/rena-wasm/pkg-web
```

```html
<script type="module">
  import init, { query } from "./pkg-web/rena_wasm.js";
  await init();
  const out = query(`<http://example.org/a> <http://example.org/knows> <http://example.org/b> .`,
                    `SELECT ?o WHERE { <http://example.org/a> ?p ?o }`, "json");
  document.body.textContent = out;
</script>
```

### 4. 数据装载格式（full 档七格式）

`data` 参数自动嗅探：Turtle / N-Triples / TriG / N-Quads / JSON-LD / RDF-XML /（RDFa——feature gate 内）。

## 验证

- 步骤 2 的 SELECT 恰返回 `Carol` 一行；ASK 返回 `boolean:true`。
- 重复调用同一 `query`：数据每次独立装载（无状态单发形态）；要跨查询复用，用 Store 句柄形态（npm 包 `@rena/engine` 封装，见 crate README——句柄形态点查 0.10ms 级，单发 406ms → 句柄后是数量级差）。

## 边界与排障

- **单线程**：wasm32-unknown-unknown 无线程池；重查询会占用主线程（浏览器可放 Web Worker）。
- **墙钟退化**：wasm 下 `Instant` 为零流逝垫片——不设墙钟护栏（`--max-query-ms` 语义仅服务形态）。
- **disk 不可用**：嵌入式只有内存形态；持久化走服务形态（`--storage disk`）。
- **slim 档装载面收窄**：json-ld/rdfxml/rdfa 三格式不在内（体积优先场景）。
- 构建报 wasm-bindgen 版本错：以 `Cargo.lock` 中 `wasm-bindgen` 版本为准装同版 CLI，`--target nodejs`（不是 `node`）。

## 深入

- [rena-wasm crate 文档](../../../crates/rena-wasm/src/lib.rs) —— 出口族与形态三锚
- [deployment.md 嵌入式场景](../deployment.md) —— 服务/嵌入式选型
- [api-reference](../api-reference.md) —— HTTP 形态同引擎对照
