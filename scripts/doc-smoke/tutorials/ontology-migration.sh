#!/usr/bin/env bash
# doc-smoke: ontology-migration.md —— 教程可执行性实测（批 CD 分片 g2）。
# 端口段【3128】；二进制 target/release/rena.exe；不起 docker。
# 断言 = ontology-migration.md「逐步实操」每个「→ 结果」+「验证」1~6 全条
#（kill+restart 段按教程 docker kill 语义 = owner PID 硬杀）。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG="ontology-migration"
PORT=3128
WORK="$ROOT/target/doc-smoke/$SLUG"
DATA="$WORK/data"
LOG="$WORK/server.log"
OWNER="$WORK/rena-$PORT.owner"
PASS=0; TOTAL=0
ONT1="http://ex/ontology/1"
ONT2="http://ex/ontology/2"
SHAPES_G="http://ex/shapes"

[ -x "$BIN" ] || { echo "FAIL: 无 release 二进制（$BIN）"; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "FAIL: 需要 jq"; exit 1; }

http() { NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost curl -s "$@"; }

port_pid() {
  netstat -ano | LC_ALL=C awk -v p=":$PORT" 'toupper($1)=="TCP" && $4=="LISTENING" \
    && ($2 ~ p"$") {print $5; exit}' | tr -d '\r'
}
stop_owned() { # owner 文件唯一凭据；kill → netstat 复查 → taskkill //F 兜底
  local pid="" i
  [ -f "$OWNER" ] || return 0
  pid="$(sed -n 's/^pid=//p' "$OWNER" | head -1)"
  rm -f "$OWNER"
  [ -n "$pid" ] || return 0
  kill "$pid" 2>/dev/null || true
  for ((i=0; i<3; i++)); do [ -z "$(port_pid)" ] && return 0; sleep 1; done
  taskkill //F //PID "$pid" >/dev/null 2>&1 || true
  for ((i=0; i<10; i++)); do [ -z "$(port_pid)" ] && return 0; sleep 1; done
  echo "[cleanup] FAIL：端口 $PORT 仍被占用"; return 1
}
exit_cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  stop_owned || rc=1
  if [ -n "$(port_pid)" ]; then echo "SMOKE $SLUG FAIL (port $PORT 未释放)"; rc=1; fi
  exit "$rc"
}
trap exit_cleanup EXIT
trap 'exit 130' INT TERM

check() { # desc expected actual
  TOTAL=$((TOTAL+1))
  if [ "$2" = "$3" ]; then
    PASS=$((PASS+1)); echo "  [$TOTAL] PASS  $1"
  else
    echo "  [$TOTAL] FAIL  $1（期望 '$2'，实际 '${3:0:300}'）"
  fi
}
check_contains() { # desc expected_substring actual
  TOTAL=$((TOTAL+1))
  if printf '%s' "$3" | grep -qF -- "$2"; then
    PASS=$((PASS+1)); echo "  [$TOTAL] PASS  $1"
  else
    echo "  [$TOTAL] FAIL  $1（期望含 '$2'，实际 '${3:0:300}'）"
  fi
}

start_rena() { # nohup 三重脱离 + 端口反查原生 PID 记 owner
  ( cd "$ROOT" || exit 1
    NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
      nohup "$BIN" serve --storage disk --dir "$DATA" --dataset-name default \
        --port "$PORT" >"$LOG" 2>&1 </dev/null &
  ) >/dev/null 2>&1 </dev/null
  local pid="" i
  for ((i=0; i<30; i++)); do pid="$(port_pid)"; [ -n "$pid" ] && break; sleep 1; done
  [ -n "$pid" ] || { echo "FAIL: 服务未起"; tail -15 "$LOG" 2>/dev/null || true; return 1; }
  printf 'type=rena\npid=%s\n' "$pid" > "$OWNER"
  for ((i=0; i<30; i++)); do
    http -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null && return 0
    sleep 1
  done
  echo "FAIL: ping 超时"; return 1
}

BASE="http://127.0.0.1:$PORT/dataset/default"
q() { http -X POST "$BASE/sparql" -H 'Content-Type: application/sparql-query' \
        -H 'Accept: application/sparql-results+json' --data-binary "$1"; }
qcount() { q "$1" | jq -r '.results.bindings[0].c.value // empty' 2>/dev/null || true; }
gsp_default() { # payload → code
  http -o /dev/null -w '%{http_code}' -X POST "$BASE/data?default" \
    -H 'Content-Type: application/n-triples' --data-binary "$1" 2>/dev/null
}
migrate() { # JSON body → "code|body"（stdout 两行：code 与 body）
  local bf; bf="$(mktemp)"
  local code; code="$(http -o "$bf" -w '%{http_code}' -X POST "$BASE/migration" \
    -H 'Content-Type: application/json' -d "$1" 2>/dev/null)" || code="ERR"
  echo "$code"; cat "$bf" 2>/dev/null || true; rm -f "$bf"
}

# ---- 第 0 步：起实例 + 播种 + 注册 v1 现役 ----
rm -rf "$WORK"; mkdir -p "$DATA"
start_rena
check "0.1 /\$/ping" '{"status":"ok"}' "$(http "http://127.0.0.1:$PORT/\$/ping")"
code="$(gsp_default '<urn:m:s1> <urn:m:old> "v1" .
<urn:m:s2> <urn:m:old> "v2" .
<urn:m:s3> <urn:m:old> "v3" .')"
check "0.2 GSP 播种 3 条（默认图 POST 恒 200）" "200" "$code"

r1="$(http -X POST \
  "$BASE/ontology/versions?graph=http%3A%2F%2Fex%2Fontology%2F1&versionInfo=1.0&makeCurrent=true" \
  -H 'Content-Type: text/turtle' \
  --data-binary '<http://ex/ontology/1> a <http://www.w3.org/2002/07/owl#Ontology> .')"
check "0.3 注册 v1 → 201 current" \
  '{"graph":"http://ex/ontology/1","status":"current","versionInfo":"1.0"}' \
  "$(echo "$r1" | jq -c '{graph, status, versionInfo}')"
TOTAL=$((TOTAL+1))
if [ "$(echo "$r1" | jq -r '.registryGraph')" = "urn:rena:sys:ontology:default" ]; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  0.4 registryGraph = urn:rena:sys:ontology:{ds}"
else
  echo "  [$TOTAL] FAIL  0.4 registryGraph：$r1"
fi

# ---- 第 1 步：注册 v2（非现役）+ 列表 ----
r2="$(http -X POST \
  "$BASE/ontology/versions?graph=http%3A%2F%2Fex%2Fontology%2F2&versionInfo=2.0&makeCurrent=false" \
  -H 'Content-Type: text/turtle' \
  --data-binary '<http://ex/ontology/2> a <http://www.w3.org/2002/07/owl#Ontology> .')"
check "1.1 注册 v2 → 201 registered（先挂非现役）" \
  '{"graph":"http://ex/ontology/2","status":"registered","versionInfo":"2.0"}' \
  "$(echo "$r2" | jq -c '{graph, status, versionInfo}')"
vl="$(http "$BASE/ontology/versions")"
check "1.2 版本列表恰 2 条" "2" "$(echo "$vl" | jq -r '.versions | length')"
check "1.3 current 指针 = ont1（验证 1）" "$ONT1" "$(echo "$vl" | jq -r '.current')"
check "1.4 v1 在列表中 status=current" "current" \
  "$(echo "$vl" | jq -r '.versions[] | select(.graph == "http://ex/ontology/1") | .status')"

# ---- 第 2 步：dryRun 影子试算（验证 2） ----
MIG_SCRIPT='DELETE { ?s <urn:m:old> ?o } INSERT { ?s <urn:m:new> ?o } WHERE { ?s <urn:m:old> ?o }'
dr="$(migrate "{\"script\":\"$MIG_SCRIPT\",\"dryRun\":true,\"note\":\"rename-predicate\"}")"
# migrate 输出 = 第一行 code + 第二行 body（body 自身单行 JSON）
dr_code="$(echo "$dr" | sed -n '1p')"
dr_body="$(echo "$dr" | sed -n '2p')"
check "2.1 dryRun → 200" "200" "$dr_code"
check "2.2 dryRun 响应 migrated=false" "false" "$(echo "$dr_body" | jq -r '.migrated')"
check "2.3 dryRun 净删 = 3" "3" "$(echo "$dr_body" | jq -r '.deleteCount')"
check "2.4 dryRun 净增 = 3" "3" "$(echo "$dr_body" | jq -r '.insertCount')"
check "2.5 未配 shapesGraph 时 conforms=null" "null" "$(echo "$dr_body" | jq -r '.conforms')"
check "2.6 operationCount = 1" "1" "$(echo "$dr_body" | jq -r '.operationCount')"
check "2.7 dryRun 后默认图旧谓语计数仍 = 3（零副作用）" "3" \
  "$(qcount 'SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:m:old> ?o }')"

# ---- 第 3 步：执行迁移（单事务终写 + current 原子翻转——验证 3） ----
mr="$(migrate "{\"script\":\"$MIG_SCRIPT\",\"makeCurrent\":\"$ONT2\",\"note\":\"rename-predicate\"}")"
mr_code="$(echo "$mr" | head -1)"; mr_body="$(echo "$mr" | sed -n '2p')"
check "3.1 执行迁移 → 200" "200" "$mr_code"
check "3.2 migrated=true" "true" "$(echo "$mr_body" | jq -r '.migrated')"
check "3.3 deleteCount=3 / insertCount=3" "3|3" \
  "$(echo "$mr_body" | jq -r '"\(.deleteCount)|\(.insertCount)"')"
check "3.4 fromVersion = ont1" "$ONT1" "$(echo "$mr_body" | jq -r '.fromVersion')"
check "3.5 current 原子翻转 = ont2" "$ONT2" "$(echo "$mr_body" | jq -r '.current')"
check "3.6 previousCurrent = [ont1]" "[\"$ONT1\"]" "$(echo "$mr_body" | jq -c '.previousCurrent')"
check "3.7 查询面旧谓语 = 0" "0" "$(qcount 'SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:m:old> ?o }')"
check "3.8 查询面新谓语 = 3" "3" "$(qcount 'SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:m:new> ?o }')"
check "3.9 审计图 MigrationRecord outcome=committed" "committed" \
  "$(q 'SELECT ?o WHERE { GRAPH <urn:rena:sys:audit> { ?r a <https://rena.dev/ns/MigrationRecord> ; <https://rena.dev/ns/outcome> ?o } }' | jq -r '.results.bindings[0].o.value // empty')"
AUDIT_N="$(qcount 'SELECT (COUNT(*) AS ?c) WHERE { GRAPH <urn:rena:sys:audit> { ?r a <https://rena.dev/ns/MigrationRecord> } }')"

# ---- 第 4 步：SHACL 门 422 零残留（验证 4） ----
code="$(http -o /dev/null -w '%{http_code}' -X POST "$BASE/data?graph=http%3A%2F%2Fex%2Fshapes" \
  -H 'Content-Type: text/turtle' \
  --data-binary 'PREFIX sh: <http://www.w3.org/ns/shacl#>
PREFIX ex: <http://ex/>
ex:ThingShape a sh:NodeShape ; sh:targetClass ex:Thing ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ] .')"
check "4.1 shapes 图装载（命名图新建）" "201" "$code"
sr="$(migrate '{"script":"INSERT DATA { <urn:x> a <http://ex/Thing> }","shapesGraph":"http://ex/shapes"}')"
sr_code="$(echo "$sr" | head -1)"; sr_body="$(echo "$sr" | sed -n '2p')"
check "4.2 违例迁移 → 422" "422" "$sr_code"
check "4.3 conforms=false" "false" "$(echo "$sr_body" | jq -r '.conforms')"
check "4.4 violationCount=1" "1" "$(echo "$sr_body" | jq -r '.violationCount')"
check "4.5 focusNodes=[\"<urn:x>\"]" '["<urn:x>"]' "$(echo "$sr_body" | jq -c '.focusNodes')"
check "4.6 违例写入零残留（Thing 计数=0）" "0" \
  "$(qcount 'SELECT (COUNT(*) AS ?c) WHERE { ?s a <http://ex/Thing> }')"
check "4.7 current 未翻（仍 ont2）" "$ONT2" "$(http "$BASE/ontology/versions" | jq -r '.current')"
check "4.8 审计图零新增 MigrationRecord" "$AUDIT_N" \
  "$(qcount 'SELECT (COUNT(*) AS ?c) WHERE { GRAPH <urn:rena:sys:audit> { ?r a <https://rena.dev/ns/MigrationRecord> } }')"

# ---- 第 5 步：钉扎读（验证 5） ----
ver="$(http "$BASE/version")"
check "5.1 version 端点 {committedVersion, pinnedCount}" '{"pinnedCount":0}' \
  "$(echo "$ver" | jq -c '{pinnedCount}')"
TOTAL=$((TOTAL+1))
if echo "$ver" | jq -e '.committedVersion != null' >/dev/null 2>&1; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  5.2 committedVersion 非空"
else
  echo "  [$TOTAL] FAIL  5.2 committedVersion 缺：$ver"
fi
pinbf="$(mktemp)"
pincode="$(http -o "$pinbf" -w '%{http_code}' -X POST "$BASE/pins" 2>/dev/null)" || pincode="ERR"
pin="$(cat "$pinbf" 2>/dev/null || true)"; rm -f "$pinbf"
TID="$(echo "$pin" | jq -r '.ticketId // empty' 2>/dev/null || true)"
check "5.3 POST /pins → 201" "201" "$pincode"
TOTAL=$((TOTAL+1))
if [ -n "$TID" ]; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  5.4 票含 ticketId=$TID"
else
  echo "  [$TOTAL] FAIL  5.4 票缺 ticketId：$pin"
fi
TOTAL=$((TOTAL+1))
if echo "$pin" | jq -e '(.version != null) and (.pinnedAtMs != null)' >/dev/null 2>&1; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  5.5 票含 version/pinnedAtMs"
else
  echo "  [$TOTAL] FAIL  5.5 票缺字段：$pin"
fi
code="$(gsp_default '<urn:p:after> <urn:p:pin> "later" .')"
check "5.6 出票后外部写（默认图 200）" "200" "$code"
check "5.7 持票查询冻结：COUNT = 出票时刻 3" "3" \
  "$(http -X POST "$BASE/sparql?version=$TID" -H 'Content-Type: application/sparql-query' \
     --data-binary 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' | jq -r '.results.bindings[0].c.value')"
check "5.8 无票查询最新视图：COUNT = 4" "4" \
  "$(qcount 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }')"
code="$(http -o /dev/null -w '%{http_code}' -X DELETE "$BASE/pins/$TID" 2>/dev/null)"
check "5.9 DELETE 票 → 204" "204" "$code"
code="$(http -o /dev/null -w '%{http_code}' -X POST "$BASE/sparql?version=$TID" \
  -H 'Content-Type: application/sparql-query' \
  --data-binary 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' 2>/dev/null)"
check "5.10 已释放票 → 410" "410" "$code"

# ---- 第 6 步：kill 重启 + 会话 resume（验证 6） ----
sj="$(http -X POST "$BASE/agent/sessions" -H 'Content-Type: application/json' \
  -d '{"agentId":"howto-agent"}')"
SID="$(echo "$sj" | jq -r '.sessionId // empty')"
TOTAL=$((TOTAL+1))
if [ -n "$SID" ]; then PASS=$((PASS+1)); echo "  [$TOTAL] PASS  6.1 开会话 201（sessionId=$SID）"
else echo "  [$TOTAL] FAIL  6.1 开会话失败：$sj"; fi
# 硬杀（教程 docker kill = SIGKILL 语义）+ 原地重启
pid="$(sed -n 's/^pid=//p' "$OWNER" | head -1)"
taskkill //F //PID "$pid" >/dev/null 2>&1
for i in $(seq 1 15); do [ -z "$(port_pid)" ] && break; sleep 1; done
rm -f "$OWNER"
start_rena
code="$(gsp_default '<urn:d:a> <urn:d:p> "drift" .')"
check "6.2 重启后外部写（默认图 200）" "200" "$code"
rj="$(http -X POST "$BASE/agent/sessions/$SID/resume" -H 'Content-Type: application/json' -d '{}')"
check "6.3 resume → resumed=true（跨重启重钉）" "true" "$(echo "$rj" | jq -r '.resumed')"
rj2="$(http -X POST "$BASE/agent/sessions/$SID/resume" -H 'Content-Type: application/json' -d '{}')"
d_rec="$(echo "$rj2" | jq -r '.drift.recorded // empty')"
d_cur="$(echo "$rj2" | jq -r '.drift.current // empty')"
TOTAL=$((TOTAL+1))
if [ -n "$d_rec" ] && [ -n "$d_cur" ] && [ "$d_cur" -gt "$d_rec" ] 2>/dev/null; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  6.4 drift 精确呈报（recorded=$d_rec < current=$d_cur——外部写推进）"
else
  echo "  [$TOTAL] FAIL  6.4 drift 异常（recorded=${d_rec:-?} current=${d_cur:-?}）：$rj2"
fi

echo
if [ $PASS -eq $TOTAL ]; then
  echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"
else
  echo "SMOKE $SLUG FAIL ($PASS/$TOTAL)"
fi
[ $PASS -eq $TOTAL ]
