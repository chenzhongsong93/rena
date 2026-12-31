#!/usr/bin/env bash
# doc-smoke: shacl-validation.md —— 教程可执行性实测（批 CD 分片）。
# 断言来源：docs/user-guide/howto/shacl-validation.md「逐步实操」与「验证」段逐条「→」。
# 端口 3146（本组专属段 3141~3149，绝不占用 3030/3031/3045）。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
[ -x "$BIN" ] || { echo "FAIL: $BIN 不存在（先 cargo build --release -p rena）"; exit 1; }
SLUG="shacl-validation"
PORT=3146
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

req() {
  local b="$WORK/.body" h="$WORK/.headers"
  RCODE="$(curl -s -o "$b" -D "$h" -w '%{http_code}' "$@" || true)"
  RBODY="$(cat "$b" 2>/dev/null || true)"
  RHEAD="$(cat "$h" 2>/dev/null || true)"
}

jpy() { # $1=python 源（操作 d）；输入 = $WORK/.body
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
process_snapshot() {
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

write_owner() {
  local snapshot marker tmp="$OWNER.tmp.$$"
  snapshot="$(process_snapshot "$1" 2>/dev/null || true)"
  [ -n "$snapshot" ] || { log "owner FAIL：无法读取 PID $1"; return 1; }
  marker="${snapshot%%$'\t'*}"
  printf 'schemaVersion=1\nrunId=%s\npid=%s\nstartedMarker=%s\ntype=rena\n' \
    "$RUN_ID" "$1" "$marker" >"$tmp"
  mv -f "$tmp" "$OWNER"
}

owned_alive() {
  local snapshot
  snapshot="$(process_snapshot "$1" 2>/dev/null || true)"; [ -n "$snapshot" ] || return 1
  [ "${snapshot%%$'\t'*}" = "$2" ] || return 1
  local cmd_lower="${snapshot#*$'\t'}" cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  [[ "${cmd_lower,,}" =~ $cmd_re ]] || return 1
  return 0
}

rena_start() {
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

SHACL="http://127.0.0.1:$PORT/dataset/default/shacl"

# ============ 1. 装载待校验数据（教程步骤 1 逐字） ============
cat >"$WORK/people.ttl" <<'EOF'
@prefix ex: <http://example.org/ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:alice a ex:Person ; ex:name "Alice" ; ex:age 30 ; ex:email "alice@example.org" .
ex:bob   a ex:Person ; ex:name "Bob" , "Bobby" ; ex:age -5 ; ex:email "not-an-email" .
ex:carol a ex:Person .
EOF
cat >"$WORK/shape.ttl" <<'EOF'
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

log "启动 rena（memory / default 数据集，端口 $PORT）"
rena_start

req -X POST "http://127.0.0.1:$PORT/dataset/default/data?default" \
  -H 'Content-Type: text/turtle' --data-binary @"$WORK/people.ttl"
check SH-01 "GSP POST 装载待校验数据 → 200" 200 "$RCODE"

# ============ 2. 首次校验（教程步骤 2：422 + 恰 4 条违例） ============
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/shape.ttl"
check SH-02 "首次校验 → 422 且 conforms=false 且 bindings 恰 4" "422|false|4" \
  "$RCODE|$(jpy 'print(str(d["head"]["conforms"]).lower())')|$(jpy 'print(len(d["results"]["bindings"]))')"
check SH-03 "组件 IRI：MinCount/MaxCount/MinInclusive/Pattern 各恰 1" "OK" "$(jpy '
from collections import Counter
c = Counter(r["sourceConstraintComponent"]["value"].rsplit("#", 1)[1] for r in d["results"]["bindings"])
want = {"MinCountConstraintComponent": 1, "MaxCountConstraintComponent": 1,
        "MinInclusiveConstraintComponent": 1, "PatternConstraintComponent": 1}
print("OK" if dict(c) == want else "BAD:" + json.dumps(dict(c)))')"

# ============ 3. 修数据 → 合规（教程步骤 3） ============
req -X POST "http://127.0.0.1:$PORT/dataset/default/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example.org/ns#>
DELETE DATA { ex:bob ex:name "Bob" , "Bobby" ; ex:age -5 ; ex:email "not-an-email" } ;
INSERT DATA { ex:bob ex:name "Bob" ; ex:age 41 ; ex:email "bob@example.org" .
              ex:carol ex:name "Carol" . }'
check SH-04 "修数据 UPDATE（先删坏值再插——集合语义）→ 204" 204 "$RCODE"
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/shape.ttl"
check SH-05 "修复后校验 → 200 + conforms=true + bindings 空" "200|true|0" \
  "$RCODE|$(jpy 'print(str(d["head"]["conforms"]).lower())')|$(jpy 'print(len(d["results"]["bindings"]))')"

# ============ 4. 参数与装载错误面（教程「边界」各条） ============
req -X POST "$SHACL?format=yaml" -H 'Content-Type: text/turtle' --data-binary @"$WORK/shape.ttl"
check SH-06 "?format=yaml → 400（只认 turtle|json）" 400 "$RCODE"
req -X POST "$SHACL?graph=notaurl" -H 'Content-Type: text/turtle' --data-binary @"$WORK/shape.ttl"
check SH-07 "?graph=非绝对 IRI → 400" 400 "$RCODE"
req -X POST "$SHACL" -H 'Content-Type: application/xml' --data-binary '<x/>'
check SH-08 "Content-Type 不支持 → 415" 415 "$RCODE"
printf 'this is @@@ not turtle' >"$WORK/bad.ttl"
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/bad.ttl"
check SH-09 "shapes 解析失败 → 400" 400 "$RCODE"

# ============ 5. 命名图 + Turtle 报告（教程步骤 4） ============
req -X POST "http://127.0.0.1:$PORT/dataset/default/data?graph=urn:demo:people-v2" \
  -H 'Content-Type: text/turtle' --data-binary @"$WORK/people.ttl"
check SH-10 "POST 命名图 people-v2（脏数据）→ 201" 201 "$RCODE"
req -X POST "$SHACL?graph=urn:demo:people-v2&format=turtle" \
  -H 'Content-Type: text/turtle' --data-binary @"$WORK/shape.ttl"
tt_ok=no
printf '%s' "$RBODY" | grep -q 'ValidationReport' && printf '%s' "$RBODY" | grep -q 'focusNode' && tt_ok=yes
check SH-11 "命名图校验 + turtle 报告 → 422 且含 ValidationReport/focusNode" "422+yes" "$RCODE+$tt_ok"

# ============ 6. SHACL-SPARQL 约束（教程步骤 5） ============
cat >"$WORK/sparql-shape.ttl" <<'EOF'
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
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/sparql-shape.ttl"
check SH-12 "SPARQL 约束（当前无 forbidden）→ 200" 200 "$RCODE"
req -X POST "http://127.0.0.1:$PORT/dataset/default/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example.org/ns#>
INSERT DATA { ex:dave a ex:Person ; ex:name "forbidden" }'
check SH-13 "插入 dave（name=forbidden）→ 204" 204 "$RCODE"
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/sparql-shape.ttl"
sc_ok=no
printf '%s' "$RBODY" | grep -q 'SPARQLConstraintComponent' && printf '%s' "$RBODY" | grep -q 'forbidden' && sc_ok=yes
check SH-14 "SPARQL 约束命中 → 422 + SPARQLConstraintComponent + message 文案" "422+yes" "$RCODE+$sc_ok"

# ============ 7. SHACL 1.2 Rules + sh:entailment（教程步骤 6 带对照） ============
req -X POST "http://127.0.0.1:$PORT/dataset/default/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example.org/ns#>
INSERT DATA { ex:bob a ex:Person ; ex:friend ex:caren .
              ex:caren a ex:Person .
              ex:friend a ex:SymmetricProperty . }'
check SH-15 "播种单向 friend + 对称性声明 → 204" 204 "$RCODE"
cat >"$WORK/rules-shape.ttl" <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .
ex:G a sh:ShapesGraph ;
  sh:entailment sh:Rules ;
  sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.org/ns#" ] .
ex:FriendShape a sh:NodeShape ;
  sh:targetObjectsOf ex:friend ;
  sh:property [ sh:path ex:friend ; sh:minCount 1 ] .
ex:SymRule a sh:SPARQLRule ;
  sh:construct """
    CONSTRUCT { ?o ?p ?s . } WHERE { ?p a ex:SymmetricProperty . ?s ?p ?o . }
  """ .
EOF
cat >"$WORK/rules-shape-off.ttl" <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .
ex:G a sh:ShapesGraph ;
  sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.org/ns#" ] .
ex:FriendShape a sh:NodeShape ;
  sh:targetObjectsOf ex:friend ;
  sh:property [ sh:path ex:friend ; sh:minCount 1 ] .
ex:SymRule a sh:SPARQLRule ;
  sh:construct """
    CONSTRUCT { ?o ?p ?s . } WHERE { ?p a ex:SymmetricProperty . ?s ?p ?o . }
  """ .
EOF
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/rules-shape.ttl"
check SH-16 "带 sh:entailment sh:Rules → 规则先推理补齐 → 200+conforms" "200|true" \
  "$RCODE|$(jpy 'print(str(d["head"]["conforms"]).lower())')"
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/rules-shape-off.ttl"
check SH-17 "去 entailment 声明（对照）→ 规则不执行 → 422" 422 "$RCODE"

# ============ 8. deactivated 语句级注解（教程步骤 7） ============
cat >"$WORK/deactivated-shape.ttl" <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .
ex:LegacyShape a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:property [ sh:path ex:legacyId ; sh:minCount 1 ] {| sh:deactivated true |} .
EOF
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/deactivated-shape.ttl"
check SH-18 "deactivated 约束 → 0 条 binding（数据全不满足也不违例）" "0" \
  "$(jpy 'print(len(d["results"]["bindings"]))')"

# 教程「边界」：Warning 级结果 = HTTP 200 + conforms=false 双口径
req -X POST "http://127.0.0.1:$PORT/dataset/default/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example.org/ns#>
INSERT DATA { ex:erin a ex:Person ; ex:name "Erin" ; ex:age 16 }'
check SH-19 "插入 erin（age=16）→ 204" 204 "$RCODE"
cat >"$WORK/warn-shape.ttl" <<'EOF'
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .
ex:AgeWarn a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:property [
    sh:path ex:age ; sh:minInclusive 18 ;
    sh:severity sh:Warning ;
  ] .
EOF
req -X POST "$SHACL" -H 'Content-Type: text/turtle' --data-binary @"$WORK/warn-shape.ttl"
check SH-20 "Warning 级 → HTTP 200（无 Violation）但 conforms=false（双口径）" "200|false" \
  "$RCODE|$(jpy 'print(str(d["head"]["conforms"]).lower())')"

rena_stop
if [ "$PASS" -eq "$TOTAL" ]; then echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"; exit 0
else echo "SMOKE $SLUG FAIL ($PASS/$TOTAL)"; exit 1; fi
