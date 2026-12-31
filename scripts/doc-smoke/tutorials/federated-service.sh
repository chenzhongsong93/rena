#!/usr/bin/env bash
# doc-smoke: federated-service.md —— 教程可执行性实测（批 CE 分片）。
# 断言来源：docs/user-guide/howto/federated-service.md「逐步实操」与「验证」段。
# 端口 3150/3151（本组专属段 3150~3153）。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
[ -x "$BIN" ] || { echo "FAIL: $BIN 不存在（先 cargo build --release -p rena）"; exit 1; }
SLUG="federated-service"; PORT_A=3150; PORT_B=3151
WORK="$ROOT/target/doc-smoke/$SLUG"
PASS=0; TOTAL=0
rm -rf "$WORK"; mkdir -p "$WORK"

check() { TOTAL=$((TOTAL+1)); if [ "$2" = "$3" ] || { [ -n "${4:-}" ] && [[ "$3" =~ $4 ]]; }; then PASS=$((PASS+1)); echo "  [$1] PASS"; else echo "  [$1] FAIL（期望 [$2] 实得 [$3]）"; fi; }
# 简化形态：check <id> <期望值> <实际值> [正则形态]

PID_A=""; PID_B=""
cleanup() {
  for pid in $PID_A $PID_B; do
    [ -n "$pid" ] && taskkill //F //PID "$pid" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

start_rena() { # $1=port $2=pid out var
  ( cd "$ROOT" && nohup "$BIN" serve --storage memory --port "$1" >"$WORK/log.$1" 2>&1 </dev/null & ) >/dev/null 2>&1
  local i pid=""
  for ((i=0;i<30;i++)); do
    pid="$(netstat -ano | awk -v p=":$1" '$2 ~ p"$" && /LISTENING/ {print $NF; exit}' | tr -d '\r')"
    [ -n "$pid" ] && break; sleep 1
  done
  [ -n "$pid" ] || { echo "FAIL: 端口 $1 未监听"; tail -5 "$WORK/log.$1"; exit 1; }
  for ((i=0;i<30;i++)); do
    curl -sf "http://127.0.0.1:$1/\$/ping" >/dev/null 2>&1 && break; sleep 1
  done
  eval "$2=$pid"
}

echo "== 起两实例（A=查询方 $PORT_A，B=数据方 $PORT_B）=="
start_rena "$PORT_A" PID_A
start_rena "$PORT_B" PID_B

echo "== B 写数据 =="
RCODE="$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:$PORT_B/dataset/default/data?default" \
  -H 'Content-Type: text/turtle' \
  --data-binary '# turtle
@prefix ex: <http://e/> . ex:a ex:name "Alan" .')"
check "write-B" "200/201" "$RCODE" '^(200|201)$'

echo "== A 联邦查询（SERVICE 命中 B）=="
BODY="$(curl -s -X POST "http://127.0.0.1:$PORT_A/dataset/default/query" \
  -H 'Content-Type: application/sparql-query' \
  --data-binary "SELECT ?s ?n WHERE { SERVICE <http://127.0.0.1:$PORT_B/dataset/default/query> { ?s <http://e/name> ?n } }")"
echo "$BODY" | grep -q "Alan" && R=hit || R=miss
check "fed-hit" "hit" "$R"

echo "== 白名单拒绝面（默认 loopback-only——192.0.2.1 不在内）=="
RCODE="$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:$PORT_A/dataset/default/query" \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'SELECT ?s WHERE { SERVICE <http://192.0.2.1/query> { ?s ?p ?o } }')"
case "$RCODE" in 4*|5*) R=rej;; *) R="bad:$RCODE";; esac
check "ssrf-reject" "rej" "$R"

echo "[$SLUG] $PASS/$TOTAL"
[ "$PASS" -eq "$TOTAL" ]
