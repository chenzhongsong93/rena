#!/usr/bin/env bash
# doc-smoke: scenario-whatif.md —— 教程可执行性实测（批 CE 分片）。
# 断言来源：docs/user-guide/howto/scenario-whatif.md「逐步实操」段。
# 端口 3152。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
[ -x "$BIN" ] || { echo "FAIL: $BIN 不存在"; exit 1; }
SLUG="scenario-whatif"; PORT=3152
WORK="$ROOT/target/doc-smoke/$SLUG"
PASS=0; TOTAL=0
rm -rf "$WORK"; mkdir -p "$WORK"

check() { TOTAL=$((TOTAL+1)); if [ "$2" = "$3" ] || { [ -n "${4:-}" ] && [[ "$3" =~ $4 ]]; }; then PASS=$((PASS+1)); echo "  [$1] PASS"; else echo "  [$1] FAIL（期望 [$2] 实得 [$3]）"; fi; }

PID=""
cleanup() { [ -n "$PID" ] && taskkill //F //PID "$PID" >/dev/null 2>&1 || true; }
trap cleanup EXIT

( cd "$ROOT" && nohup "$BIN" serve --storage disk --dir "$WORK/data" --port "$PORT" >"$WORK/log" 2>&1 </dev/null & ) >/dev/null 2>&1
for ((i=0;i<30;i++)); do
  PID="$(netstat -ano | awk -v p=":$PORT" '$2 ~ p"$" && /LISTENING/ {print $NF; exit}' | tr -d '\r')"
  [ -n "$PID" ] && break; sleep 1
done
[ -n "$PID" ] || { echo "FAIL: 启动失败"; tail -5 "$WORK/log"; exit 1; }
for ((i=0;i<30;i++)); do curl -sf "http://127.0.0.1:$PORT/\$/ping" >/dev/null 2>&1 && break; sleep 1; done

B="http://127.0.0.1:$PORT/dataset/default"

echo "== 基线数据 =="
RCODE="$(curl -s -o /dev/null -w '%{http_code}' -X POST "$B/data?default" -H 'Content-Type: text/turtle' \
  --data-binary '# turtle
@prefix ex: <http://e/> . ex:main ex:status "stable" .')"
check "seed" "200/201" "$RCODE" '^(200|201)$'

echo "== 创建 scenario =="
BODY="$(curl -s -X POST "$B/scenario?name=urn:sc:plan-b")"
echo "$BODY" | grep -q '"forkTxid"' && R=ok || R="bad:$BODY"
check "create-201" "ok" "$R"

echo "== 假设写入 scenario 图 =="
RCODE="$(curl -s -o /dev/null -w '%{http_code}' -X POST "$B/data?graph=urn:sc:plan-b" -H 'Content-Type: text/turtle' \
  --data-binary '# turtle
@prefix ex: <http://e/> . ex:plan-b ex:status "active" .')"
check "sc-write" "200/201" "$RCODE" '^(200|201)$'

echo "== 合并回主图（净新增）=="
BODY="$(curl -s -X POST "$B/scenario/merge" -H 'Content-Type: application/json' --data-binary '{"name":"urn:sc:plan-b"}')"
echo "$BODY" | grep -q '"merged":true' && R=ok || R="bad:$BODY"
check "merge" "ok" "$R"
echo "$BODY" | grep -q '"appliedDels":0' && R=ok || R="bad:$BODY"
check "preserve-baseline-no-delete" "ok" "$R"

BODY="$(curl -s -X POST "$B/query" -H 'Content-Type: application/sparql-query' \
  --data-binary 'ASK { <http://e/main> <http://e/status> "stable" }')"
echo "$BODY" | grep -Eq '"boolean"[[:space:]]*:[[:space:]]*true' && R=ok || R="bad:$BODY"
check "baseline-still-visible" "ok" "$R"

BODY="$(curl -s -X POST "$B/scenario/merge" -H 'Content-Type: application/json' --data-binary '{"name":"urn:sc:plan-b"}')"
echo "$BODY" | grep -q '"appliedAdds":0' && R=ok || R="bad:$BODY"
check "repeat-merge-no-op" "ok" "$R"

echo "== 合并后主图可见 =="
BODY="$(curl -s -X POST "$B/query" -H 'Content-Type: application/sparql-query' \
  --data-binary 'SELECT ?s WHERE { ?s <http://e/status> "active" }')"
echo "$BODY" | grep -q "plan-b" && R=ok || R="bad:$BODY"
check "merged-visible" "ok" "$R"

echo "== 释放 =="
RCODE="$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "$B/scenario?name=urn:sc:plan-b")"
check "delete" "200" "$RCODE"

echo "== 未注册 scenario 合并 404 =="
RCODE="$(curl -s -o /dev/null -w '%{http_code}' -X POST "$B/scenario/merge" -H 'Content-Type: application/json' --data-binary '{"name":"urn:sc:ghost"}')"
check "ghost-404" "404" "$RCODE"

echo "[$SLUG] $PASS/$TOTAL"
[ "$PASS" -eq "$TOTAL" ]
