#!/usr/bin/env bash
# doc-smoke: oag-tools-action.md —— 教程可执行性实测（DOC-SMOKE-001 分件）。
# 端口段 3151；二进制 target/release/rena.exe。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG="oag-tools-action"
PORT=3151
WORK="$ROOT/target/doc-smoke/$SLUG"
DIR="$WORK/data"
LOG="$WORK/server.log"
PID_FILE="$WORK/server.pid"
PASS=0; TOTAL=0

[ -x "$BIN" ] || { echo "FAIL: 无 release 二进制"; exit 1; }
rm -rf "$WORK"; mkdir -p "$DIR"

cat > "$WORK/actions.ttl" <<'EOF'
PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <http://example.org/ns#>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<http://example.org/action/SetNodeStatus>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:node ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:status ; sh:datatype xsd:string ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "INSERT { ?node <http://example.org/ns/status> ?status } WHERE {}" .
EOF

cat > "$WORK/oag-tools.ttl" <<'EOF'
PREFIX ex:  <http://example.org/>
PREFIX oag: <https://rena.dev/oag#>

ex:findPerson a oag:DataTool ;
    oag:name "findPerson" ;
    oag:description "按名字查人物及其关系" ;
    oag:sparql "SELECT ?p ?rel ?other WHERE { ?p <http://example.org/name> $name ; ?rel ?other }" ;
    oag:param [ oag:pname "name" ; oag:required true ] .

ex:personGraph a oag:LogicTool ;
    oag:name "personGraph" ;
    oag:description "人物认识子图" ;
    oag:sparql "CONSTRUCT { ?p <http://example.org/knows> ?o } WHERE { ?p <http://example.org/knows> ?o }" .

ex:setStatus a oag:ActionTool ;
    oag:name "setStatus" ;
    oag:description "设置节点状态（业务写）" ;
    oag:actionTypeIri <http://example.org/action/SetNodeStatus> .
EOF

cleanup() {
  local rc=$?
  if [ -f "$PID_FILE" ]; then
    local pid; pid="$(cat "$PID_FILE" 2>/dev/null || true)"
    if [ -n "$pid" ]; then
      kill "$pid" 2>/dev/null || true
      sleep 1
      if netstat -ano | grep "LISTENING" | grep -q ":$PORT .*.$pid"; then
        taskkill //F //PID "$pid" >/dev/null 2>&1 || true
      fi
    fi
  fi
  exit $rc
}
trap cleanup EXIT

# 起服务（nohup 三重脱离 + 端口反查原生 PID）
( cd "$ROOT" && nohup "$BIN" serve --storage disk --dir "$DIR" --dataset-name default \
    --port $PORT --actions-file "$WORK/actions.ttl" --oag-tools-file "$WORK/oag-tools.ttl" \
    >"$LOG" 2>&1 </dev/null & )
for i in $(seq 1 30); do
  pid="$(netstat -ano | awk -v p=":$PORT" '$0 ~ p && /LISTENING/ {print $NF; exit}' | tr -d '\r')"
  [ -n "$pid" ] && break
  sleep 1
done
[ -n "$pid" ] || { echo "FAIL: 服务未起"; tail -20 "$LOG"; exit 1; }
echo "$pid" > "$PID_FILE"
for i in $(seq 1 30); do
  curl -sf --max-time 3 "http://127.0.0.1:$PORT/\$/ping" >/dev/null 2>&1 && break
  sleep 1
done

check() { # desc expected_substring actual
  TOTAL=$((TOTAL+1))
  if printf '%s' "$3" | grep -qF "$2"; then
    PASS=$((PASS+1)); echo "  [$TOTAL] PASS  $1"
  else
    echo "  [$TOTAL] FAIL  $1（期望含 '$2'，实际: ${3:0:200}）"
  fi
}

# 步骤 4：装载示例数据
code="$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:$PORT/dataset/default/data?default" \
  -H "Content-Type: text/turtle" \
  --data-binary 'PREFIX : <http://example.org/>
:alice :name "Alice" ; :knows :bob . :bob :name "Bob" .')"
[ "$code" = 200 ] || { echo "FAIL: 数据装载 HTTP $code"; exit 1; }

# 步骤 5：发现工具——三类
tools="$(curl -s "http://127.0.0.1:$PORT/dataset/default/oag/tools")"
check "发现 DataTool" '"findPerson"' "$tools"
check "发现 LogicTool" '"personGraph"' "$tools"
check "发现 ActionTool" '"setStatus"' "$tools"

# 步骤 6：DataTool 调用体 {"params":{...}}
r="$(curl -s -X POST "http://127.0.0.1:$PORT/dataset/default/oag/tools/findPerson" \
  -H "Content-Type: application/json" -d '{"params":{"name":"Alice"}}')"
check "DataTool 结果含 alice" 'http://example.org/alice' "$r"

# 步骤 7：LogicTool CONSTRUCT → Turtle
r="$(curl -s -X POST "http://127.0.0.1:$PORT/dataset/default/oag/tools/personGraph" \
  -H "Content-Type: application/json" -d '{"params":{}}')"
check "LogicTool CONSTRUCT Turtle" 'http://example.org/knows' "$r"

# 步骤 8：ActionTool → Committed 回执
r="$(curl -s -X POST "http://127.0.0.1:$PORT/dataset/default/oag/tools/setStatus" \
  -H "Content-Type: application/json" \
  -d '{"params":{"node":{"@id":"http://example.org/alice"},"status":"active"}}')"
check "ActionTool 回执 Committed" '"Committed"' "$r"
check "ActionTool edits_applied=1" '"edits_applied":1' "$r"

# 业务图可见
r="$(curl -s -X POST "http://127.0.0.1:$PORT/dataset/default/sparql" \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'SELECT ?v WHERE { <http://example.org/alice> <http://example.org/ns/status> ?v }')"
check "业务写入可见 active" 'active' "$r"

# 步骤 9：直接 action 提交 + 幂等
r="$(curl -s -X POST "http://127.0.0.1:$PORT/dataset/default/action/SetNodeStatus" \
  -H "Content-Type: application/json" \
  -d '{"params":{"node":{"@id":"http://example.org/alice"},"status":"active"}}')"
check "action 直接提交 Committed" '"Committed"' "$r"

# 审计双档
r="$(curl -s -X POST "http://127.0.0.1:$PORT/dataset/default/sparql" \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> { ?s ?p ?o } }')"
oag_n="$(printf '%s' "$r" | jq -r '.results.bindings[0].n.value // empty' 2>/dev/null || true)"
TOTAL=$((TOTAL+1))
if [ "${oag_n:-0}" -ge 1 ] 2>/dev/null; then PASS=$((PASS+1)); echo "  [$TOTAL] PASS  OAG calls 审计档有记录（n=$oag_n）"
else echo "  [$TOTAL] FAIL  OAG calls 审计档为空"; fi
r="$(curl -s -X POST "http://127.0.0.1:$PORT/dataset/default/sparql" \
  -H "Content-Type: application/sparql-query" \
  --data-binary 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:sys:audit> { ?s ?p ?o } }')"
sys_n="$(printf '%s' "$r" | jq -r '.results.bindings[0].n.value // empty' 2>/dev/null || true)"
TOTAL=$((TOTAL+1))
if [ "${sys_n:-0}" -ge 1 ] 2>/dev/null; then PASS=$((PASS+1)); echo "  [$TOTAL] PASS  action 系统审计档有记录（n=$sys_n）"
else echo "  [$TOTAL] FAIL  action 系统审计档为空"; fi

echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"
[ $PASS -eq $TOTAL ]
