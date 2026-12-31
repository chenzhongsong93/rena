#!/usr/bin/env bash
# doc-smoke: event-calculus.md —— 教程可执行性实测（批 CD 分片）。
# 断言来源：docs/user-guide/howto/event-calculus.md「逐步实操」与「验证」段逐条「→」。
# 端口 3141（本组专属段 3141~3149，绝不占用 3030/3031/3045）。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
[ -x "$BIN" ] || { echo "FAIL: $BIN 不存在（先 cargo build --release -p rena）"; exit 1; }
SLUG="event-calculus"
PORT=3141
WORK="$ROOT/target/doc-smoke/$SLUG"
LOG="$WORK/rena.log"
OWNER="$WORK/rena.owner"
RUN_ID="docsmoke-$SLUG-$$"
PASS=0; TOTAL=0

rm -rf "$WORK"; mkdir -p "$WORK"

log()   { echo "[$SLUG] $*"; }
check() { # id desc expected actual
  TOTAL=$((TOTAL+1))
  if [ "$3" = "$4" ]; then PASS=$((PASS+1)); echo "  [$1] PASS  $2"
  else echo "  [$1] FAIL  $2（expected [$3] got [$4]）"; fi
}

req() { # curl 参数透传；RCODE/RBODY/RHEAD 全局
  local b="$WORK/.body" h="$WORK/.headers"
  RCODE="$(curl -s -o "$b" -D "$h" -w '%{http_code}' "$@" || true)"
  RBODY="$(cat "$b" 2>/dev/null || true)"
  RHEAD="$(cat "$h" 2>/dev/null || true)"
}

jpy() { # $1=脚本（python 源，操作 d）；输入 = $WORK/.body
  python - "$WORK/.body" "$1" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1], encoding="utf-8"))
except Exception as e:
    print("JSON_ERR", e); sys.exit(0)
exec(sys.argv[2])
PY
}

# —— 进程管理：nohup 三重脱离 + netstat 端口反查原生 PID + owner 文件（绝不按端口盲杀） ——
process_snapshot() { # native pid -> startedMarker<TAB>commandLine
  local pid=$1 ps output
  if command -v powershell.exe >/dev/null 2>&1; then
    ps="\$p=Get-CimInstance Win32_Process -Filter \"ProcessId = $pid\"; if (\$null -ne \$p) { \$m=\$p.CreationDate.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ss.fffffffZ'); \$c=[string]\$p.CommandLine; \$c=\$c -replace '[\\r\\n\\t]',' '; Write-Output (\$m + [char]9 + \$c) }"
    output="$(powershell.exe -NoProfile -NonInteractive -Command "$ps" 2>/dev/null | tr -d '\r')"
    [ -n "$output" ] || return 1
    printf '%s\n' "$output"; return 0
  fi
  [ -r "/proc/$pid/stat" ] && [ -r "/proc/$pid/cmdline" ] || return 1
  local stat rest marker command
  stat="$(</proc/$pid/stat)"; rest="${stat##*) }"; read -r -a rest <<<"$rest"
  marker="proc:${rest[19]:-}"; command="$(tr '\0' ' ' <"/proc/$pid/cmdline")"
  printf '%s\t%s\n' "$marker" "$command"
}

write_owner() { # $1=native pid
  local snapshot marker tmp="$OWNER.tmp.$$"
  snapshot="$(process_snapshot "$1" 2>/dev/null || true)"
  [ -n "$snapshot" ] || { log "owner FAIL：无法读取 PID $1"; return 1; }
  marker="${snapshot%%$'\t'*}"
  printf 'schemaVersion=1\nrunId=%s\npid=%s\nstartedMarker=%s\ntype=rena\n' \
    "$RUN_ID" "$1" "$marker" >"$tmp"
  mv -f "$tmp" "$OWNER"
}

owned_alive() { # $1=native pid $2=startedMarker（身份匹配才视为同进程）
  local snapshot
  snapshot="$(process_snapshot "$1" 2>/dev/null || true)"; [ -n "$snapshot" ] || return 1
  [ "${snapshot%%$'\t'*}" = "$2" ] || return 1
  local cmd_lower="${snapshot#*$'\t'}" cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  [[ "${cmd_lower,,}" =~ $cmd_re ]] || return 1
  return 0
}

rena_start() { # $@ = serve 之后的参数
  ( cd "$ROOT" || exit 1
    nohup "$BIN" serve --port "$PORT" "$@" >"$LOG" 2>&1 </dev/null &
  ) >/dev/null 2>&1 </dev/null
  local native_pid="" i snapshot
  for ((i=0; i<30; i++)); do
    native_pid="$(netstat -ano | awk -v p=":$PORT" '$2 ~ p"$" && /LISTENING/ {print $NF; exit}' | tr -d '\r')"
    [ -n "$native_pid" ] && break
    sleep 1
  done
  [ -n "$native_pid" ] || { log "错误：端口 $PORT 未监听（启动失败）"; tail -30 "$LOG" || true; return 1; }
  snapshot="$(process_snapshot "$native_pid" 2>/dev/null || true)"
  local cmd_lower="${snapshot#*$'\t'}" cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  [[ "${cmd_lower,,}" =~ $cmd_re ]] || { log "错误：端口 $PORT 被非 rena 进程（PID $native_pid）占用，拒绝接管"; return 1; }
  write_owner "$native_pid" || return 1
  for ((i=0; i<30; i++)); do
    req -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null && return 0
    sleep 1
  done
  log "rena 就绪超时"; tail -30 "$LOG" || true; return 1
}

rena_stop() {
  local key value owner_run="" owner_pid="" owner_started="" i
  [ -f "$OWNER" ] || return 0
  while IFS='=' read -r key value; do
    case "$key" in runId) owner_run=$value;; pid) owner_pid=$value;; startedMarker) owner_started=$value;; esac
  done <"$OWNER"
  if [ "$owner_run" != "$RUN_ID" ] || ! [[ "$owner_pid" =~ ^[0-9]+$ ]] || [ -z "$owner_started" ]; then
    log "cleanup FAIL：owner record 不完整或非本轮，禁止终止（$OWNER）"; return 1
  fi
  if ! owned_alive "$owner_pid" "$owner_started"; then rm -f "$OWNER"; return 0; fi
  taskkill //T //PID "$owner_pid" >/dev/null 2>&1 || kill "$owner_pid" 2>/dev/null || true
  for ((i=0; i<50; i++)); do owned_alive "$owner_pid" "$owner_started" || break; sleep 0.2; done
  if owned_alive "$owner_pid" "$owner_started"; then
    taskkill //T //F //PID "$owner_pid" >/dev/null 2>&1 || kill -9 "$owner_pid" 2>/dev/null || true
  fi
  for ((i=0; i<50; i++)); do owned_alive "$owner_pid" "$owner_started" || break; sleep 0.1; done
  ! owned_alive "$owner_pid" "$owner_started" || { log "cleanup FAIL：owned PID $owner_pid 仍存活"; return 1; }
  rm -f "$OWNER"
}

port_free() { netstat -ano | awk -v p=":$PORT" '$2 ~ p"$" && /LISTENING/' | grep -q . && return 1 || return 0; }

cleanup() {
  rena_stop || true
  if port_free; then log "cleanup：端口 $PORT 已空"; else log "cleanup WARN：端口 $PORT 仍被占用（外部进程？）"; fi
}
trap cleanup EXIT

Q="http://127.0.0.1:$PORT/dataset/default/query"
UP="http://127.0.0.1:$PORT/dataset/default/update"

# holdsAt 断言助手：$1/$2/$3 = s/p/v 本地名，$4 = 时间词法
ask_holds() {
  req -G "$Q" --data-urlencode "query=PREFIX rena: <https://rena.dev/fn#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ASK { FILTER(rena:holdsAt(<http://example.org/city#$1>, <http://example.org/city#$2>, <http://example.org/city#$3>, \"$4\"^^xsd:dateTime)) }"
  printf '%s' "$RBODY" | python -c 'import json,sys; print(str(json.load(sys.stdin)["boolean"]).lower())' 2>/dev/null || echo JSON_ERR
}

# ============ 1. 装载教程语料（教程步骤 1~2 逐字） ============
cat >"$WORK/city-events.ttl" <<'EOF'
@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix city: <http://example.org/city#> .

city:f-lamp-on ec:fluentOf city:lamp  ; ec:prop city:power     ; ec:value city:on .
city:f-pei-2f  ec:fluentOf city:pei   ; ec:prop city:locatedAt ; ec:value city:inn-2f .
city:f-seal    ec:fluentOf city:seal  ; ec:prop city:state     ; ec:value city:warded .

city:f-lamp-on ec:initially "2026-01-01T00:00:00Z"^^xsd:dateTime .
city:e-blackout ec:happensAt "2026-01-01T01:00:00Z"^^xsd:dateTime ; ec:terminates city:f-lamp-on .
city:e-repower  ec:happensAt "2026-01-01T02:00:00Z"^^xsd:dateTime ; ec:initiates city:f-lamp-on .
city:e-again    ec:happensAt "2026-01-01T03:00:00Z"^^xsd:dateTime ; ec:terminates city:f-lamp-on .

city:e-pei-up   ec:happensAt "2026-01-01T04:00:00Z"^^xsd:dateTime ; ec:initiates city:f-pei-2f .
city:e-pei-down ec:happensAt "2026-01-01T05:00:00Z"^^xsd:dateTime ; ec:terminates city:f-pei-2f .
city:e-pei-up2  ec:happensAt "2026-01-01T06:00:00Z"^^xsd:dateTime ; ec:initiates city:f-pei-2f .
city:e-pei-out  ec:happensAt "2026-01-01T10:00:00Z"^^xsd:dateTime ; ec:terminates city:f-pei-2f .

city:e-ward   ec:happensAt "2026-01-01T07:00:00Z"^^xsd:dateTime ; ec:initiates city:f-seal .
city:e-break  ec:happensAt "2026-01-01T08:00:00Z"^^xsd:dateTime ; ec:terminates city:f-seal .
city:e-reward ec:happensAt "2026-01-01T09:00:00Z"^^xsd:dateTime ; ec:initiates city:f-seal .
EOF

log "启动 rena（memory / default 数据集，端口 $PORT）"
rena_start

req -X POST "http://127.0.0.1:$PORT/dataset/default/data?default" \
  -H 'Content-Type: text/turtle' --data-binary @"$WORK/city-events.ttl"
check EC-01 "GSP POST 装载事件语料到默认图 → 200" 200 "$RCODE"

req -X POST "$UP" -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX city: <http://example.org/city#>
INSERT DATA { city:pei a city:Character }'
check EC-02 "补 city:pei a city:Character（步骤 3 前置）→ 204" 204 "$RCODE"

# ============ 2. 时刻判定 holdsAt（教程验证表逐行） ============
check EC-03 "holdsAt(灯亮, 00:30) → true（initially 期灯亮）"  "true"  "$(ask_holds lamp power on '2026-01-01T00:30:00Z')"
check EC-04 "holdsAt(灯亮, 01:00) → false（断电瞬时已灭——区间终点不含）" "false" "$(ask_holds lamp power on '2026-01-01T01:00:00Z')"
check EC-05 "holdsAt(灯亮, 02:00) → true（重启瞬时已亮——区间起点含）"   "true"  "$(ask_holds lamp power on '2026-01-01T02:00:00Z')"
check EC-06 "holdsAt(灯亮, 03:30) → false" "false" "$(ask_holds lamp power on '2026-01-01T03:30:00Z')"
check EC-07 "holdsAt(灯亮, 01:30) → false（教程步骤 3 实测箭头）" "false" "$(ask_holds lamp power on '2026-01-01T01:30:00Z')"
check EC-08 "holdsAt(裴澈在二楼, 04:00) → true"  "true"  "$(ask_holds pei locatedAt inn-2f '2026-01-01T04:00:00Z')"
check EC-09 "holdsAt(裴澈在二楼, 05:00) → false" "false" "$(ask_holds pei locatedAt inn-2f '2026-01-01T05:00:00Z')"
check EC-10 "holdsAt(封印加护, 08:00) → false（破碎瞬时失去加护）" "false" "$(ask_holds seal state warded '2026-01-01T08:00:00Z')"
check EC-11 "holdsAt(封印加护, 9999-12-31) → true（开区间恒成立）" "true" "$(ask_holds seal state warded '9999-12-31T00:00:00Z')"

# 教程步骤 3 第二个查询（BGP + FILTER 混用，t=06:30 → 裴澈命中）
req -G "$Q" --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#>
PREFIX city: <http://example.org/city#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
SELECT ?who WHERE {
  ?who a city:Character .
  FILTER(rena:holdsAt(?who, city:locatedAt, city:inn-2f, "2026-01-01T06:30:00Z"^^xsd:dateTime))
}'
check EC-12 "混用查询 t=06:30 → 恰 1 行 = pei" "OK" "$(jpy '
rows = d["results"]["bindings"]
print("OK" if len(rows) == 1 and rows[0]["who"]["value"] == "http://example.org/city#pei" else "BAD:" + json.dumps(rows))')"

# ============ 3. 事件时序与区间相交（教程步骤 4） ============
req -G "$Q" --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#>
ASK { FILTER(rena:happenedBefore(<http://example.org/city#e-blackout>, <http://example.org/city#e-repower>)) }'
check EC-13 "happenedBefore(断电, 重启) → true" "true" "$(printf '%s' "$RBODY" | python -c 'import json,sys; print(str(json.load(sys.stdin)["boolean"]).lower())')"

ov() { # $1..$4 = 四个时间词法
  req -G "$Q" --data-urlencode "query=PREFIX rena: <https://rena.dev/fn#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
ASK { FILTER(rena:intervalOverlap(\"$1\"^^xsd:dateTime, \"$2\"^^xsd:dateTime, \"$3\"^^xsd:dateTime, \"$4\"^^xsd:dateTime)) }"
  printf '%s' "$RBODY" | python -c 'import json,sys; print(str(json.load(sys.stdin)["boolean"]).lower())' 2>/dev/null || echo JSON_ERR
}
check EC-14 "intervalOverlap([02:00,03:00)×[02:30,04:00)) → true" "true" \
  "$(ov 2026-01-01T02:00:00Z 2026-01-01T03:00:00Z 2026-01-01T02:30:00Z 2026-01-01T04:00:00Z)"
check EC-15 "intervalOverlap 相接区间 [02:00,03:00)×[03:00,04:00) → false" "false" \
  "$(ov 2026-01-01T02:00:00Z 2026-01-01T03:00:00Z 2026-01-01T03:00:00Z 2026-01-01T04:00:00Z)"

# ============ 4. 区间列举端点（教程步骤 5 + 验证表） ============
req "http://127.0.0.1:$PORT/dataset/default/ec/intervals"
check EC-16 "intervals 全量 → 3 条 fluent" "3" "$(jpy 'print(len(d["fluents"]))')"

req -G "http://127.0.0.1:$PORT/dataset/default/ec/intervals" \
  --data-urlencode 's=http://example.org/city#lamp'
check EC-17 "intervals?s=灯 → [[null,01:00],[02:00,03:00]]（initially 起点 null）" "MATCH" "$(jpy '
expected = {"fluents": [{"s": "http://example.org/city#lamp", "p": "http://example.org/city#power", "v": "http://example.org/city#on",
  "intervals": [[None, "2026-01-01T01:00:00Z"], ["2026-01-01T02:00:00Z", "2026-01-01T03:00:00Z"]]}]}
print("MATCH" if d == expected else "MISMATCH:" + json.dumps(d, ensure_ascii=False))')"

req -G "http://127.0.0.1:$PORT/dataset/default/ec/intervals" \
  --data-urlencode 'p=http://example.org/city#locatedAt'
check EC-18 "intervals?p=locatedAt → 恰 1 条（power/state 被排除）" "OK" "$(jpy '
f = d["fluents"]
print("OK" if len(f) == 1 and f[0]["p"] == "http://example.org/city#locatedAt" else "BAD:" + json.dumps(f))')"

req "http://127.0.0.1:$PORT/dataset/missing/ec/intervals"
check EC-19 "GET /dataset/missing/ec/intervals → 404" 404 "$RCODE"

# 命名图数据（教程步骤 5 后半：graph= 形态）
cat >"$WORK/another-events.ttl" <<'EOF'
@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:demo:ec:> .
ex:e1 ec:happensAt "2027-01-01T00:00:00Z"^^xsd:dateTime ; ec:initiates ex:f1 .
ex:f1 ec:fluentOf ex:carol ; ec:prop ex:at ; ec:value ex:loc3 .
EOF
req -X POST "http://127.0.0.1:$PORT/dataset/default/data?graph=urn:demo:ec:g1" \
  -H 'Content-Type: text/turtle' --data-binary @"$WORK/another-events.ttl"
check EC-20 "POST 命名图 urn:demo:ec:g1 → 201" 201 "$RCODE"
req "http://127.0.0.1:$PORT/dataset/default/ec/intervals?graph=urn:demo:ec:g1"
check EC-21 "intervals?graph=g1 → 1 条，s=carol" "OK" "$(jpy '
f = d["fluents"]
print("OK" if len(f) == 1 and f[0]["s"] == "urn:demo:ec:carol" else "BAD:" + json.dumps(f))')"

# ============ 5. 写后缓存世代刷新（教程步骤 6，含同数量替换与 value 替换） ============
check EC-22 "holdsAt(封印加护, 2030) → true（首查构建缓存）" "true" "$(ask_holds seal state warded '2030-01-01T00:00:00Z')"

req -X POST "$UP" -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ec: <https://rena.dev/ec#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
DELETE { <http://example.org/city#e-reward> ec:happensAt ?t }
INSERT { <http://example.org/city#e-reward> ec:happensAt "2026-01-01T09:30:00Z"^^xsd:dateTime }
WHERE { <http://example.org/city#e-reward> ec:happensAt ?t }'
check EC-23 "一删一增改 happensAt（同数量替换）→ 204" 204 "$RCODE"
check EC-24 "替换后 holdsAt(封印加护, 09:15) → false" "false" "$(ask_holds seal state warded '2026-01-01T09:15:00Z')"
check EC-25 "替换后 holdsAt(封印加护, 09:35) → true" "true"  "$(ask_holds seal state warded '2026-01-01T09:35:00Z')"

req -X POST "$UP" -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ec: <https://rena.dev/ec#>
DELETE { <http://example.org/city#f-seal> ec:value <http://example.org/city#warded> }
INSERT { <http://example.org/city#f-seal> ec:value <http://example.org/city#re-warded> }
WHERE {}'
check EC-26 "只改 fluent ec:value（不动 happensAt）→ 204" 204 "$RCODE"
req -G "http://127.0.0.1:$PORT/dataset/default/ec/intervals" \
  --data-urlencode 'v=http://example.org/city#warded'
check EC-27 "?v=旧值 warded → 0 条（缓存立即失效）" "0" "$(jpy 'print(len(d["fluents"]))')"
req -G "http://127.0.0.1:$PORT/dataset/default/ec/intervals" \
  --data-urlencode 'v=http://example.org/city#re-warded'
check EC-28 "?v=新值 re-warded → 1 条且 s=seal" "OK" "$(jpy '
f = d["fluents"]
print("OK" if len(f) == 1 and f[0]["s"] == "http://example.org/city#seal" else "BAD:" + json.dumps(f))')"

rena_stop
if [ "$PASS" -eq "$TOTAL" ]; then echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"; exit 0
else echo "SMOKE $SLUG FAIL ($PASS/$TOTAL)"; exit 1; fi
