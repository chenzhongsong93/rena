#!/usr/bin/env bash
# doc-smoke: embedded-sdk.md —— 教程可执行性实测（DOC-SMOKE-001 分件）。
# 形态：构建 wasm32 nodejs 档 → Node 实跑 SELECT/传递闭包/ASK。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
SLUG="embedded-sdk"
WORK="$ROOT/target/doc-smoke/$SLUG"
PASS=0; TOTAL=0

command -v node >/dev/null || { echo "SKIP 不可测：node 不存在"; exit 1; }
rustup target list --installed 2>/dev/null | grep -q wasm32-unknown-unknown \
  || { echo "FAIL: wasm32 目标未安装（rustup target add wasm32-unknown-unknown）"; exit 1; }

rm -rf "$WORK"; mkdir -p "$WORK"

# 1. 构建（wasm-bindgen CLI 与 lockfile 版本精确同版——教程「边界」段第一条）
WB_VER="$(grep -A1 '^name = "wasm-bindgen"$' "$ROOT/Cargo.lock" | grep -oP '(?<=version = ")[^"]+')"
command -v wasm-bindgen >/dev/null || cargo install wasm-bindgen-cli --version "$WB_VER" --locked >/dev/null 2>&1
mkdir -p "$WORK/pkg"
( cd "$ROOT" && cargo build -p rena-wasm --release --target wasm32-unknown-unknown ) >"$WORK/build.log" 2>&1 \
  || { tail -20 "$WORK/build.log"; echo "FAIL: wasm 构建失败"; exit 1; }
wasm-bindgen "$ROOT/target/wasm32-unknown-unknown/release/rena_wasm.wasm" \
  --target nodejs --out-dir "$WORK/pkg" >/dev/null 2>&1 \
  || { echo "FAIL: wasm-bindgen 失败（CLI 版本须 = $WB_VER）"; exit 1; }
echo "  [1] PASS  wasm 构建链（wasm-bindgen $WB_VER）"; PASS=$((PASS+1)); TOTAL=$((TOTAL+1))

# 2. Node 实跑教程示例（SELECT + :knows+ 传递闭包 + ASK + Turtle 出口）
cat > "$WORK/run.js" <<'EOF'
const { query, select_json } = require(process.argv[2]);
const data = `PREFIX : <http://example.org/>
:alice :knows :bob . :bob :knows :carol . :carol :name "Carol" .`;
const json = JSON.parse(query(data, `PREFIX : <http://example.org/>
SELECT ?name WHERE { :alice :knows+ ?p . ?p :name ?name }`, "json"));
const got = json.results.bindings.map(b => b.name.value).join(",");
console.log("SELECT=" + got);
const ask = JSON.parse(select_json(data, "PREFIX : <http://example.org/> ASK { :alice :knows+ :carol }"));
console.log("ASK=" + ask.boolean);
const turtle = query(data, `PREFIX : <http://example.org/>
CONSTRUCT { ?a :knows ?b } WHERE { ?a :knows+ ?b }`, "turtle");
console.log("TURTLE_LINES=" + (turtle.trim().split("\n").length));
EOF
out="$(node "$WORK/run.js" "$(cygpath -w "$WORK/pkg/rena_wasm.js")")"

TOTAL=$((TOTAL+1))
if printf '%s' "$out" | grep -q '^SELECT=Carol$'; then
  PASS=$((PASS+1)); echo "  [2] PASS  SELECT 传递闭包 → Carol"
else echo "  [2] FAIL  SELECT（实际: $out）"; fi
TOTAL=$((TOTAL+1))
if printf '%s' "$out" | grep -q '^ASK=true$'; then
  PASS=$((PASS+1)); echo "  [3] PASS  ASK 松绑出口 boolean=true"
else echo "  [3] FAIL  ASK（实际: $out）"; fi
TOTAL=$((TOTAL+1))
if printf '%s' "$out" | grep -qE '^TURTLE_LINES=[1-9][0-9]*$'; then
  PASS=$((PASS+1)); echo "  [4] PASS  CONSTRUCT → Turtle 文本非空"
else echo "  [4] FAIL  TURTLE（实际: $out）"; fi

echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"
[ $PASS -eq $TOTAL ]
