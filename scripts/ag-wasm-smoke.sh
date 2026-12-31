#!/usr/bin/env bash
# 批 AG（ADR-AG1）/ 批 AJ（ADR-AJ1~3）/ 批 AM（ADR-AM1~3）WASM 冒烟 harness——一键复演：
#   [release]      full 档 wasm32 release 构建 + nodejs 胶水 + Node 冒烟
#   [wasm-release] full 档 wasm32 wasm-release 构建 + nodejs 胶水 + Node 冒烟（体积档）
#   [slim]         批 AM slim 档（--no-default-features，star 族四格式）同面冒烟
#   [web]          批 AM web 目标（--target web）胶水 + 产物形态校验（demo 页验收素材）
#   [pkg]          批 AM npm pkg 组装（nodejs + web 双胶水）+ npm pack 清单 + publish --dry-run
#   [all]（缺省）  上述全链顺序跑 + 末尾体积对比表（批 AM 台账 §体积表数据源）
# 用法：scripts/ag-wasm-smoke.sh [release|wasm-release|slim|web|pkg|all]
# 产物：target/ag-wasm-pkg/{release,wasm-release,slim,web}/（rena_wasm.js +
#   rena_wasm.d.ts + rena_wasm_bg.wasm + smoke.cjs；web/ 为 ESM 胶水）；
#   pkg 步骤另组装 crates/rena-wasm/npm/pkg/（nodejs 胶水原名 + web 胶水改名
#   rena_wasm_web.js + 共享 rena_wasm_bg.wasm）
# 前置：rustup target add wasm32-unknown-unknown；cargo install wasm-bindgen-cli
#（版本须与 Cargo.lock 的 wasm-bindgen crate 一致——0.2.126，schema 精确匹配）；
#   Node ≥18（含 npm——pkg 步骤消费）
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

MODE="${1:-all}"
case "$MODE" in
  release | wasm-release | slim | web | pkg | all) ;;
  *)
    echo "usage: $0 [release|wasm-release|slim|web|pkg|all]" >&2
    exit 2
    ;;
esac

PKG_ROOT=target/ag-wasm-pkg
NPM_PKG=crates/rena-wasm/npm/pkg
mkdir -p "$PKG_ROOT"

# 批 AJ 冒烟面（批 AG SELECT/路径面保留回归；批 AM 注记：smoke 语料仅用
# turtle/nquads + 出口 json/tsv/turtle——**slim 档全量复用**，无需分档裁剪）：
#   ① SELECT json 主入口 + select_json 兼容别名同义  ② Property Path 闭包
#   ③ ASK tsv 真假双分支                            ④ CONSTRUCT turtle 出口
#   ⑤ NQ 命名图装载（GRAPH 作用域 + 默认图作用域）    ⑥ fail-closed 四面
write_smoke() {
  cat > "$PKG_ROOT/$1/smoke.cjs" <<'SMOKE'
// 批 AJ 冒烟面（批 AG SELECT/路径面保留回归；批 AM slim 档同面复用）：
//   ① SELECT json 主入口 + select_json 兼容别名同义  ② Property Path 闭包
//   ③ ASK tsv 真假双分支                            ④ CONSTRUCT turtle 出口
//   ⑤ NQ 命名图装载（GRAPH 作用域 + 默认图作用域）    ⑥ fail-closed 四面
//   ⑦ 批 BM Store 句柄：create_store 一次 + query_store 三次（SELECT/ASK/
//     CONSTRUCT）与单发逐字同义 + free 后失效 fail-closed + store_count 回落
const { query, query_with_format, select_json, version, create_store, query_store, free_store, store_count } = require('./rena_wasm.js');
console.log('engine:', version());
const fail = (m) => { console.error('SMOKE FAIL:', m); process.exit(1); };
const data = `@prefix : <http://ex.org/> .
:alice :knows :bob ; :name "Alice" .
:carol :knows :alice .
:dave  :knows :carol ; :knows :alice .
`;

// ① SELECT json（批 AG 面回归）：主入口与兼容别名逐字节同义
const q = 'PREFIX : <http://ex.org/>\nSELECT ?s ?o WHERE { ?s :knows ?o }';
const out = query(data, q, 'json');
const rows = JSON.parse(out).results.bindings;
if (JSON.parse(out).head.vars.join(',') !== 's,o') fail('head.vars');
if (rows.length !== 4) fail(`expected 4 rows, got ${rows.length}`);
if (!out.includes('http://ex.org/dave')) fail('dave row missing');
if (select_json(data, q) !== out) fail('select_json alias != query json');

// ② Property Path `:knows+` 传递闭包（批 AG 面：BFS 链路 wasm 侧可达）
const path_out = query(data, 'PREFIX : <http://ex.org/>\nSELECT ?x WHERE { :alice :knows+ ?x }', 'json');
if (JSON.parse(path_out).results.bindings.length !== 1) fail('property path 2hop');

// ③ ASK tsv 出口（批 AJ / ADR-AJ1）：真假双分支逐字
if (query(data, 'PREFIX : <http://ex.org/>\nASK { :alice :knows :bob }', 'tsv') !== 'true\n')
  fail('ASK tsv true');
if (query(data, 'PREFIX : <http://ex.org/>\nASK { :alice :knows :nobody }', 'tsv') !== 'false\n')
  fail('ASK tsv false');

// ④ CONSTRUCT turtle 出口（批 AJ / ADR-AJ1）：序列化 RDF 文本逐行
const turtle = query(data, 'PREFIX : <http://ex.org/>\nCONSTRUCT { ?s :peer ?o } WHERE { ?s :knows ?o }', 'turtle');
if (turtle.split('\n').filter(Boolean).length !== 4) fail('CONSTRUCT turtle 4 lines');
if (!turtle.includes('<http://ex.org/dave> <http://ex.org/peer> <http://ex.org/alice> .'))
  fail('CONSTRUCT turtle line missing');

// ⑤ NQ 装载（批 AJ / ADR-AJ2）：命名图入 MemoryDataset 命名图，
//    GRAPH 作用域命中 / 默认图作用域不命中（体内图名原样入库）
const nq = '<http://ex.org/s1> <http://ex.org/p1> "v1" <http://ex.org/g1> .\n' +
           '<http://ex.org/s2> <http://ex.org/p2> "v2" .\n';
if (query_with_format(nq, 'nquads', 'SELECT ?s WHERE { GRAPH <http://ex.org/g1> { ?s ?p ?o } }', 'tsv')
    !== '?s\n<http://ex.org/s1>\n') fail('NQ named graph');
if (query_with_format(nq, 'nquads', 'SELECT ?s WHERE { ?s ?p ?o }', 'tsv')
    !== '?s\n<http://ex.org/s2>\n') fail('NQ default graph');

// ⑥ fail-closed 四面（批 AG 三面 + 批 AJ 格式面）：Err → JS throw
let threw = 0;
for (const args of [
  [data, 'SELECT ?x WHERE { broken', 'json'],      // 坏查询
  ['not turtle', 'SELECT * WHERE { ?s ?p ?o }', 'json'], // 坏数据
  [data, 'SELECT * WHERE { ?s ?p ?o }', 'yaml'],   // 非法出口格式
  [data, 'SELECT * WHERE { ?s ?p ?o }', 'turtle'], // 形态/出口错配
]) {
  try { query(...args); } catch { threw++; }
}
if (threw !== 4) fail(`fail-closed expected 4 throws, got ${threw}`);

// ⑦ 批 BM Store 句柄 API：装载一次查询多次（对标 Oxigraph Store 复用形态）。
//    create_store 一次 → query_store 三次（SELECT/ASK/CONSTRUCT），与单发
//    query 逐字同义（复用装载零语义漂移）；free 后句柄失效 throw +
//    store_count 计数回落（泄漏观测）；错误路径（坏装载）throw 且不入表
const before = store_count();
const h = create_store(data);
if (typeof h !== 'number' || h < 1) fail(`create_store 返回异常句柄: ${h}`);
if (store_count() !== before + 1) fail(`store_count 应 ${before + 1}，实得 ${store_count()}`);
if (query_store(h, q, 'json') !== out) fail('store SELECT != 单发 query json');
if (query_store(h, 'PREFIX : <http://ex.org/>\nASK { :alice :knows :bob }', 'tsv') !== 'true\n')
  fail('store ASK tsv');
if (query_store(h, 'PREFIX : <http://ex.org/>\nCONSTRUCT { ?s :peer ?o } WHERE { ?s :knows ?o }', 'turtle') !== turtle)
  fail('store CONSTRUCT != 单发 query turtle');
// 第二轮复用（无状态残留回归）
if (query_store(h, q, 'json') !== out) fail('store 第二轮 SELECT 漂移');
// 坏装载 throw 且不入表
let badThrew = false;
try { create_store('not turtle'); } catch { badThrew = true; }
if (!badThrew) fail('create_store 坏数据应 throw');
if (store_count() !== before + 1) fail('坏装载不得残留句柄');
free_store(h);
if (store_count() !== before) fail(`free 后 store_count 应回落 ${before}，实得 ${store_count()}`);
let freedThrew = false;
try { query_store(h, q, 'json'); } catch { freedThrew = true; }
if (!freedThrew) fail('free 后 query_store 应 throw');
try { free_store(h); fail('重复 free 应 throw'); } catch {}
console.log('SMOKE PASS: rena SDK 面在 Node/wasm32 跑通（出口族 + 路径闭包 + NQ 命名图 + fail-closed 四面 + Store 句柄复用）');
SMOKE
}

# 构建档步骤：$1 = 产物子目录名（release/wasm-release/slim），$2 = cargo profile，
# $3 = 附加 cargo 参数（full 档空串 / slim 档 "--no-default-features"），
# $4/$5 = 体积数字写出变量名（raw / bindgen 后——供 all 末尾对比表消费；
# 注意 bash 变量名不得含连字符，故用下划线名）
step_build() {
  local name="$1" profile="$2" extra="${3:-}" raw_var="$4" bg_var="$5"
  echo "== [$name] [1/3] wasm32 $profile 构建（${extra:-full 档}） =="
  # shellcheck disable=SC2086
  cargo build -p rena-wasm --target wasm32-unknown-unknown --profile "$profile" $extra

  echo "== [$name] [2/3] wasm-bindgen nodejs 胶水 =="
  wasm-bindgen --target nodejs \
    "target/wasm32-unknown-unknown/$profile/rena_wasm.wasm" \
    --out-dir "$PKG_ROOT/$name"

  echo "== [$name] [3/3] Node 冒烟 =="
  write_smoke "$name"
  node "$PKG_ROOT/$name/smoke.cjs"
  local RAW BG
  RAW=$(stat -c %s "target/wasm32-unknown-unknown/$profile/rena_wasm.wasm")
  BG=$(stat -c %s "$PKG_ROOT/$name/rena_wasm_bg.wasm")
  echo "== [$name] 体积: raw=$RAW bytes / bindgen 后=$BG bytes =="
  printf -v "$raw_var" '%s' "$RAW"
  printf -v "$bg_var" '%s' "$BG"
}

# 批 AM（ADR-AM1）：web 目标胶水 + 产物形态校验。自身先确保 full 档
# wasm-release .wasm 在位（防上一手 slim 构建覆写 target 目录后误绑 slim 产物）
step_web() {
  echo "== [web] [1/2] 确保 full 档 wasm-release 构建（幂等） =="
  cargo build -p rena-wasm --target wasm32-unknown-unknown --profile wasm-release
  echo "== [web] [2/2] wasm-bindgen web 胶水 + 形态校验 =="
  wasm-bindgen --target web \
    "target/wasm32-unknown-unknown/wasm-release/rena_wasm.wasm" \
    --out-dir "$PKG_ROOT/web"
  local js="$PKG_ROOT/web/rena_wasm.js"
  for f in "$js" "$PKG_ROOT/web/rena_wasm_bg.wasm" "$PKG_ROOT/web/rena_wasm.d.ts"; do
    [ -f "$f" ] || { echo "WEB FAIL: 产物缺席 $f" >&2; exit 1; }
  done
  # 形态校验（--target web 与 nodejs 产物差异锚；wasm-bindgen 0.2.126 形态）：
  # ESM default export（`export { initSync, __wbg_init as default }`）+
  # import.meta 相对寻址（fetch 同目录 .wasm）；nodejs CJS 标记（require）不得混入
  grep -q "__wbg_init as default" "$js" || { echo "WEB FAIL: 缺 ESM default export（__wbg_init as default）" >&2; exit 1; }
  grep -q "import.meta" "$js" || { echo "WEB FAIL: 缺 import.meta 相对寻址" >&2; exit 1; }
  if grep -q "require(" "$js"; then
    echo "WEB FAIL: 混入 nodejs CJS 形态（require）" >&2; exit 1
  fi
  echo "WEB PASS: web 胶水形态校验过（ESM init / import.meta / 无 require）"
}

# 批 AM（ADR-AM2）：npm pkg 组装 + npm pack 清单 + npm publish --dry-run
step_pkg() {
  echo "== [pkg] [1/4] 组装 $NPM_PKG（nodejs 胶水原名 + web 胶水改名共享 wasm） =="
  local nodejs_js="$PKG_ROOT/wasm-release/rena_wasm.js"
  local web_js="$PKG_ROOT/web/rena_wasm.js"
  for f in "$nodejs_js" "$web_js"; do
    [ -f "$f" ] || { echo "PKG FAIL: 缺 $f——先跑 all（或 wasm-release + web）" >&2; exit 1; }
  done
  rm -rf "$NPM_PKG"
  mkdir -p "$NPM_PKG"
  cp "$PKG_ROOT/wasm-release/rena_wasm.js" \
     "$PKG_ROOT/wasm-release/rena_wasm.d.ts" \
     "$PKG_ROOT/wasm-release/rena_wasm_bg.wasm" "$NPM_PKG/"
  cp "$web_js" "$NPM_PKG/rena_wasm_web.js"
  ls -l "$NPM_PKG"

  echo "== [pkg] [2/4] npm pack（产物清单 = files 白名单核对） =="
  (cd crates/rena-wasm/npm && npm pack --pack-destination . >/dev/null)
  local tgz
  tgz=$(cd crates/rena-wasm/npm && ls -t *.tgz | head -1)
  echo "tarball: $tgz（$(stat -c %s "crates/rena-wasm/npm/$tgz") bytes）"
  tar -tzf "crates/rena-wasm/npm/$tgz" | sed 's/^/  /'

  echo "== [pkg] [3/4] npm publish --dry-run =="
  (cd crates/rena-wasm/npm && npm publish --dry-run)

  echo "== [pkg] [4/4] PKG PASS：npm 发布流 dry-run 闭环（真实发布 = 用户凭证外部动作） =="
}

case "$MODE" in
  release) step_build release release "" RAW_RELEASE BG_RELEASE ;;
  wasm-release) step_build wasm-release wasm-release "" RAW_WASMREL BG_WASMREL ;;
  slim) step_build slim wasm-release --no-default-features RAW_SLIM BG_SLIM ;;
  web) step_web ;;
  pkg) step_pkg ;;
  all)
    step_build release release "" RAW_RELEASE BG_RELEASE
    step_build wasm-release wasm-release "" RAW_WASMREL BG_WASMREL
    step_web
    step_build slim wasm-release --no-default-features RAW_SLIM BG_SLIM
    step_pkg
    echo "==== 批 AM 体积对比（wasm32，bindgen CLI 0.2.126 / nodejs 目标；AG/AJ 基线见台账） ===="
    printf '%-34s %14s %16s\n' "档" "raw(B)" "bindgen 后(B)"
    printf '%-34s %14s %16s\n' "release（full，批 AG 面）" "$RAW_RELEASE" "$BG_RELEASE"
    printf '%-34s %14s %16s\n' "wasm-release（full = 批 AJ 档）" "$RAW_WASMREL" "$BG_WASMREL"
    printf '%-34s %14s %16s\n' "wasm-release（slim，批 AM ADR-AM3）" "$RAW_SLIM" "$BG_SLIM"
    ;;
esac
