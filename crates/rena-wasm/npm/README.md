# @rena/engine — rena 嵌入式 SDK（批 AJ 脚手架 → 批 AM 发布就绪）

> 产物形态：wasm32 单模块（`rena-wasm` crate 经 `wasm-bindgen` 胶水暴露）——
> RDF 七格式装载 + SPARQL 1.1/1.2 四形态查询（SELECT/ASK/CONSTRUCT/DESCRIBE），
> **单请求单数据集无状态**：每次调用独立装载独立求值，无跨调用状态
> （浏览器场景如需常驻数据/HTTP 协议面，走 rena 服务端）。

## 安装与构建

产物不入库（本目录 `.gitignore` 排除 `pkg/`），从源码构建：

```bash
# 前置（一次性）：
#   rustup target add wasm32-unknown-unknown
#   cargo install wasm-bindgen-cli --version 0.2.126   # 须与 Cargo.lock 精确一致
#
# 批 AM 全链一键复演（release + wasm-release + slim 三档构建/冒烟
# + web 目标胶水 + npm pkg 组装 + npm pack/publish --dry-run）：
bash scripts/ag-wasm-smoke.sh all

# 产物组装到本目录 pkg/（由上述 all 的 pkg 步骤完成；布局见下节）
```

- `release`：默认优化档（调试信息在，体积大）。
- `wasm-release`（推荐）：批 AJ 体积档（根 `Cargo.toml` `[profile.wasm-release]`
  ——`opt-level="z"` + LTO + `codegen-units=1` + `panic="abort"` + `strip`），
  实测对比见 `docs/ledger/batchAJ-embedded-sdk.md` 与 `docs/ledger/batchAM-sdk2.md`。
- `slim`（批 AM / ADR-AM3）：`--no-default-features` 瘦身档——仅 star 族四格式
  （turtle/ntriples/nquads/trig），jsonld/rdfxml/rdfa 三格式参数 fail-closed
  明确报错（报错含 feature 名）；体积对比见 `docs/ledger/batchAM-sdk2.md`。

### pkg/ 产物布局（批 AM / ADR-AM2）

| 文件 | 形态 | 消费方 |
|---|---|---|
| `rena_wasm.js` | nodejs 胶水（CJS，`wasm-bindgen --target nodejs`） | Node `require` / bundler `node` 条件 |
| `rena_wasm_web.js` | web 胶水（ESM，`--target web`，default export = `init`） | 浏览器 ESM / bundler `browser` 条件 / `@rena/engine/web` 子路径 |
| `rena_wasm_bg.wasm` | wasm 二进制（双胶水共享同一份） | init() 相对拉取 |
| `rena_wasm.d.ts` | 类型声明（双目标同形） | TS 消费方 |

`main`/`types` 指 nodejs 胶水；`browser` 字段与 `exports` 的 `browser` 条件指
web 胶水——bundler 浏览器构建自动换轨，Node 端零感知。

## 示例：Node（CommonJS）

```js
const { query, query_with_format, version } = require('@rena/engine');

console.log(version()); // rena-wasm 0.1.0

const turtle = `@prefix : <http://ex.org/> .
:alice :knows :bob ; :name "Alice" .
`;

// 主入口：数据（缺省 Turtle）+ 查询 + 出口格式 → 结果文本
// SELECT/ASK → json/xml/csv/tsv；CONSTRUCT/DESCRIBE → turtle/nt
const rows = query(turtle, 'PREFIX : <http://ex.org/> SELECT ?s WHERE { ?s :knows ?o }', 'json');
const askTsv = query(turtle, 'PREFIX : <http://ex.org/> ASK { :alice :name ?n }', 'tsv'); // "true\n"
const rdfOut = query(turtle, 'PREFIX : <http://ex.org/> CONSTRUCT { ?s :peer ?o } WHERE { ?s :knows ?o }', 'turtle');

// 七格式装载（"turtle"/"ntriples"/"nquads"/"trig"/"jsonld"/"rdfxml"/"rdfa"）：
// quad 格式（NQ/TriG/JSON-LD）体内图名原样入命名图
const nq = '<http://ex.org/s1> <http://ex.org/p1> "v1" <http://ex.org/g1> .\n';
const inG = query_with_format(nq, 'nquads',
  'SELECT ?s WHERE { GRAPH <http://ex.org/g1> { ?s ?p ?o } }', 'tsv');

// 非法格式/形态错配 → 抛 JS 异常（fail-closed，不静默错答）
try { query(turtle, 'SELECT * WHERE { ?s ?p ?o }', 'yaml'); } catch (e) { /* e 为 string */ }

// Store 句柄（批 BM）：装载一次查询多次——重复查询主场景（嵌入式对标
// Oxigraph Store 形态）；单发 query 每次全量装载，大数据下重复查询代价高
const { create_store, query_store, free_store } = require('@rena/engine');
const h = create_store(turtle);                  // 装载（缺省 Turtle）→ 句柄 id（≥1）
const r1 = query_store(h, 'PREFIX : <http://ex.org/> SELECT ?s WHERE { ?s :knows ?o }', 'json');
const r2 = query_store(h, 'PREFIX : <http://ex.org/> ASK { :alice :name ?n }', 'tsv');
free_store(h);                                   // 显式释放；此后该句柄查询抛异常
```

## 示例：浏览器（ES module，批 AM / ADR-AM1）

`pkg/rena_wasm_web.js` 为 `--target web` 胶水：**ESM default export = `init`**，
`await init()` 以 `import.meta.url` 为基 fetch 同目录 `rena_wasm_bg.wasm`
（与 nodejs 目标的 `require('fs')`/initSync 形态互斥——见上表）。

```html
<script type="module">
  // 动态 import（demo/index.html 同款验收形态）
  const mod = await import('@rena/engine/web'); // 或 './pkg/rena_wasm_web.js'
  await mod.default();                           // init()：fetch + 实例化 wasm
  const out = mod.query(turtleText, 'SELECT * WHERE { ?s ?p ?o }', 'json');
  console.log(mod.version(), out);
</script>
```

验收页：`crates/rena-wasm/npm/demo/index.html`（随仓分发，不入 npm 包）——
页内动态 import web 胶水 + 自动跑一条 SELECT 渲染表格/JSON 双视图 +
fail-closed 错误面板；零外部依赖（无 CDN）。打开方式：本地 http（推荐，如
`npx serve crates/rena-wasm/npm` 后访问 `/demo/`）；直接 file:// 双击会因
浏览器 ES module CORS 限制拦截动态 import（落入错误面板并给出指引，属预期）。

## API 面（SDK 承诺面 v0，semver 0.x：minor 可破）

| 函数 | 形态 |
|---|---|
| `query(data, query, result_format) → string` | 缺省 Turtle 装载 + 四形态查询 + 六出口分派 |
| `query_with_format(data, data_format, query, result_format) → string` | 显式七格式装载 + 同上（slim 档缺席格式 fail-closed，见上） |
| `select_json(data_turtle, query) → string` | 批 AG 兼容别名（= `query(data, query, "json")`，ASK 出 boolean） |
| `create_store(data) → number` | 批 BM：装载（缺省 Turtle）入句柄表 → 句柄 id（≥1；失败抛异常不入表） |
| `create_store_with_format(data, data_format) → number` | 批 BM：显式七格式装载 → 句柄 id |
| `query_store(handle, query, result_format) → string` | 批 BM：复用已装载实例查询（出口族与 `query` 同源；无效句柄抛异常） |
| `free_store(handle)` | 批 BM：显式释放句柄（防泄漏；无效/重复 free 抛异常） |
| `store_count() → number` | 批 BM：句柄表当前大小（泄漏观测面） |
| `version() → string` | 引擎版本自识别 |

错误语义：非法格式/形态错配/解析失败/瘦身档缺席格式 → 抛 JS 异常
（thrown **string**，非 Error 对象）。函数级清单与核心 crate 消费面见
`docs/ledger/batchAJ-embedded-sdk.md` §4。

## 发布操作步骤（批 AM / ADR-AM2：dry-run 已闭环，真实发布 = 用户执行）

> 本仓不代持 npm 凭证——真实发布属用户外部动作（registry 账号 + OTP）。
> 以下步骤在本目录执行：

```bash
# 1) 构建并组装 pkg/（含 npm pack + publish --dry-run 自检，全过才算就绪）：
bash ../../scripts/ag-wasm-smoke.sh all

# 2)（可选）复核 tarball 清单 = files 白名单（package.json / README.md / pkg/ 四件）：
npm pack && tar -tzf rena-engine-0.1.0.tgz

# 3) 真实发布（用户凭证动作；scoped 包首次发布须 --access public，
#    已由 package.json publishConfig.access 固化）：
npm login
npm publish
#    注：若本机 npm registry 配置为镜像源（如 npmmirror，dry-run 输出可见），
#    发布 npmjs.org 官方源须显式指定：npm publish --registry https://registry.npmjs.org
```

版本升级：改本目录 `package.json` 与 `crates/rena-wasm/Cargo.toml` 的 `version`
（两者保持一致），重新跑步骤 1。
