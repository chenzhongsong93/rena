#!/usr/bin/env bash
# doc-smoke: docs/user-guide/howto/mcp-integration.md —— 教程「逐步实操/验证」段断言实测。
# 端口 3111（本组专属 3111~3119）；产物落 target/doc-smoke/mcp-integration/。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost
export no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG=mcp-integration
PORT=3111
BASE="http://127.0.0.1:$PORT"
DS=default
WORK="$ROOT/target/doc-smoke/$SLUG"
LOG="$WORK/rena.log"
OWNER="$WORK/rena.owner"
mkdir -p "$WORK"

PASS_N=0
FAIL_N=0
pass() { PASS_N=$((PASS_N+1)); echo "  [$1] PASS  $2"; }
fail() { FAIL_N=$((FAIL_N+1)); echo "  [$1] FAIL  $2"; }
http() { curl -sS "$@"; }

# ---------- 进程管理（形态抄 scripts/by-stream-e2e.sh：nohup 三重脱离 + 端口反查原生 PID）----------

listen_pid() { # 端口 -> 监听进程原生 PID（精确匹配本地地址列，防子串误配）
  netstat -ano | awk -v p=":$1\$" '$2 ~ p && /LISTENING/ {print $NF; exit}' | tr -d '\r'
}

assert_owned_rena() { # PID 属主校验：命令行须含 rena（绝不盲杀）
  local pid=$1 cmdline
  cmdline="$(powershell.exe -NoProfile -NonInteractive -Command \
    "(Get-CimInstance Win32_Process -Filter \"ProcessId = $pid\").CommandLine" 2>/dev/null | tr -d '\r')"
  local cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  [[ "${cmdline,,}" =~ $cmd_re ]] || { echo "PID $pid 非 rena（cmdline=$cmdline）"; return 1; }
}

rena_start() { # $@ = serve 额外参数
  rm -f "$OWNER"
  ( cd "$ROOT" || exit 1
    nohup "$BIN" serve --port "$PORT" --storage memory --dataset-name "$DS" \
      "$@" >"$LOG" 2>&1 </dev/null &
    printf '%s\n' $! > "$WORK/rena.pid.tmp"
  ) >/dev/null 2>&1 </dev/null
  rm -f "$WORK/rena.pid.tmp"
  local pid="" i
  for ((i=0; i<30; i++)); do
    pid="$(listen_pid "$PORT")"
    [ -n "$pid" ] && break
    sleep 1
  done
  [ -n "$pid" ] || { echo "错误：rena 未在端口 $PORT 监听"; tail -20 "$LOG"; return 1; }
  assert_owned_rena "$pid"
  printf 'pid=%s\n' "$pid" > "$OWNER"
  for ((i=0; i<30; i++)); do
    http -o /dev/null "$BASE/\$/ping" 2>/dev/null && return 0
    sleep 1
  done
  echo "错误：rena 就绪超时"; tail -20 "$LOG"; return 1
}

rena_stop() {
  local pid i
  [ -f "$OWNER" ] || return 0
  pid="$(sed -n 's/^pid=//p' "$OWNER" | tr -d '\r')"
  rm -f "$OWNER"
  [ -n "$pid" ] || return 0
  taskkill //T //PID "$pid" >/dev/null 2>&1 || true
  for ((i=0; i<50; i++)); do [ -z "$(listen_pid "$PORT")" ] && return 0; sleep 0.2; done
  taskkill //T //F //PID "$pid" >/dev/null 2>&1 || true
  for ((i=0; i<50; i++)); do [ -z "$(listen_pid "$PORT")" ] && return 0; sleep 0.1; done
  echo "清理 FAIL：PID $pid 仍监听 $PORT"; return 1
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  rena_stop || rc=1
  if [ -n "$(listen_pid "$PORT")" ]; then echo "清理 FAIL：端口 $PORT 仍被占用"; rc=1; fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---------- 断言小件 ----------

code() { curl -sS -o /dev/null -w '%{http_code}' "$@"; }

# SSE 响应体 -> 首个 JSON-RPC data 行（tools/list、tools/call、错误均走 SSE）
sse_json() { sed -n 's/^data: \(.*\)$/\1/p' | grep '^{' | head -1; }

# ---------- fixtures（教程 §1/§2 原文） ----------

cat > "$WORK/tools.ttl" <<'EOF'
PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/Lookup>
    a oag:DataTool ;
    oag:name "lookup" ;
    oag:description "按标签查节点" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] ;
    oag:auditLevel oag:calls .

<https://ex.dev/tool/Expand>
    a oag:LogicTool ;
    oag:name "expand" ;
    oag:sparql "CONSTRUCT { ?n <https://ex.dev/ns/known> $src } WHERE { ?n <https://ex.dev/ns/label> $src }" ;
    oag:param [ oag:pname "src" ; oag:required true ] .
EOF

cat > "$WORK/seed.ttl" <<'EOF'
<urn:demo:a> <https://ex.dev/ns/label> "alpha" .
<urn:demo:a> <https://ex.dev/ns/next> <urn:demo:b> .
<urn:demo:b> <https://ex.dev/ns/next> <urn:demo:c> .
<urn:demo:c> <https://ex.dev/ns/label> "charlie" .
EOF

MCP="$BASE/dataset/$DS/mcp"
JCT='Content-Type: application/json'
JACC='Accept: application/json, text/event-stream'

# ---------- 服务器臂 1：默认参数（--oag-tools-file + seed） ----------

rena_start --oag-tools-file "$WORK/tools.ttl" --load "$WORK/seed.ttl"

# 教程 §3：/$/health -> {"status":"ok"}
[ "$(http "$BASE/\$/health" | jq -r .status)" = "ok" ] \
  && pass mcp.1 '/$/health -> status=ok' \
  || fail mcp.1 "/$/health 实得：$(http "$BASE/\$/health" | head -c 120)"

# 教程 §4：GET /oag/tools -> name 字典序 [expand, lookup]
names=$(http "$BASE/dataset/$DS/oag/tools" | jq -c '[.tools[].name] | sort')
[ "$names" = '["expand","lookup"]' ] \
  && pass mcp.2 'oag/tools name 集合 = [expand,lookup]' \
  || fail mcp.2 "oag/tools 实得：$names"

# 教程 §5：initialize -> 200 + text/event-stream + Mcp-Session-Id + serverInfo.name=rena-mcp
http -sS -D "$WORK/init.hdr" -o "$WORK/init.body" -X POST "$MCP" \
  -H "$JCT" -H "$JACC" \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"my-agent","version":"1"}}}'
init_ct="$(grep -i '^content-type:' "$WORK/init.hdr" | tr -d '\r')"
SID="$(grep -i '^mcp-session-id:' "$WORK/init.hdr" | tr -d '\r' | awk '{print $2}')"
srv_name="$(sed -n 's/^data: //p' "$WORK/init.body" | grep '^{' | head -1 | jq -r '.result.serverInfo.name')"
if [ "$(head -1 "$WORK/init.hdr" | tr -d '\r' | awk '{print $2}')" = "200" ] \
   && [[ "$init_ct" == *text/event-stream* ]] && [ -n "$SID" ] && [ "$srv_name" = "rena-mcp" ]; then
  pass mcp.3 'initialize: 200 + SSE + Mcp-Session-Id + serverInfo.name=rena-mcp'
else
  fail mcp.3 "status/CT/SID/server 实得：$(head -1 "$WORK/init.hdr" | tr -d '\r') | $init_ct | SID=$SID | $srv_name"
fi

# 教程 §6：tools/list（会话+协议版本头）→ 与 oag/tools 同源
list_json=$(http -X POST "$MCP" -H "$JCT" -H "$JACC" -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' | sse_json)
mcp_names=$(echo "$list_json" | jq -c '[.result.tools[].name] | sort')
[ "$mcp_names" = "$names" ] \
  && pass mcp.4 'MCP tools/list name 集合 == oag/tools（同源）' \
  || fail mcp.4 "tools/list 实得：$mcp_names"

# 教程 §7：tools/call lookup -> isError=false + bindings[0].node.value=urn:demo:a
call_body=$(http -X POST "$MCP" -H "$JCT" -H "$JACC" -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"lookup","arguments":{"label":"alpha"}}}')
call_json=$(echo "$call_body" | sse_json)
is_err=$(echo "$call_json" | jq -r '.result.isError')
node_v=$(echo "$call_json" | jq -r '.result.content[0].text' | jq -r '.results.bindings[0].node.value')
[ "$is_err" = "false" ] && [ "$node_v" = "urn:demo:a" ] \
  && pass mcp.5 'tools/call lookup: isError=false + node=urn:demo:a' \
  || fail mcp.5 "isError=$is_err node=$node_v"

# 教程验证段：MCP 结果与直接 POST /oag/tools/lookup 深度同源
direct=$(http -X POST "$BASE/dataset/$DS/oag/tools/lookup" -H "$JCT" \
  -d '{"params":{"label":"alpha"}}')
mcp_inner=$(echo "$call_json" | jq -r '.result.content[0].text' | jq -c .)
[ "$(echo "$mcp_inner" | jq -cS .)" = "$(echo "$direct" | jq -cS .)" ] \
  && pass mcp.6 'MCP text 载荷 == 直接 oag/tools/lookup 响应（深度同源）' \
  || fail mcp.6 "MCP=$(echo "$mcp_inner" | head -c 160) direct=$(echo "$direct" | head -c 160)"

# 教程边界：未知工具 -> JSON-RPC -32602
unk=$(http -X POST "$MCP" -H "$JCT" -H "$JACC" -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}' | sse_json | jq -r '.error.code')
[ "$unk" = "-32602" ] \
  && pass mcp.7 '未知工具 -> -32602' \
  || fail mcp.7 "error.code 实得：$unk"

# 教程边界：非字符串参数值 -> -32602
badt=$(http -X POST "$MCP" -H "$JCT" -H "$JACC" -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"lookup","arguments":{"label":42}}}' | sse_json | jq -r '.error.code')
[ "$badt" = "-32602" ] \
  && pass mcp.8 '非字符串参数 -> -32602' \
  || fail mcp.8 "error.code 实得：$badt"

# 教程验证段：审计唯一（一次成功 MCP 调用；请求级拒绝不入档）
# 注意顺序：须在「缺 required 参数」探针之前断言（该探针属已解析工具的调用期
# 失败，会入档一条 callStatus=error——产品真实语义，见 ADR-AP3）。
audit_n=$(http -X POST "$BASE/dataset/$DS/sparql" -H 'Content-Type: application/sparql-query' \
  -H 'Accept: application/sparql-results+json' \
  -d 'SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> { ?c <https://rena.dev/oag#tool> "lookup" ; <https://rena.dev/oag#toolType> "mcp" } }' \
  | jq -r '.results.bindings[0].n.value')
[ "$audit_n" = "1" ] \
  && pass mcp.9 '审计 tool=lookup toolType=mcp 计数=1（协议级拒绝不入档）' \
  || fail mcp.9 "审计计数实得：$audit_n"

# 教程 §7 注意语义：缺 required 参数 -> isError=true + 文案「参数解析失败」
miss=$(http -X POST "$MCP" -H "$JCT" -H "$JACC" -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' \
  -d '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"lookup"}}' | sse_json)
miss_err=$(echo "$miss" | jq -r '.result.isError')
miss_txt=$(echo "$miss" | jq -r '.result.content[0].text')
[ "$miss_err" = "true" ] && [[ "$miss_txt" == *参数解析失败* ]] \
  && pass mcp.10 '缺 required 参数 -> isError=true +「参数解析失败」' \
  || fail mcp.10 "isError=$miss_err text=${miss_txt:0:120}"

# 教程 §8：server/discover -> 200 单 JSON（application/json）+ tools capability
disc_hdr=$(http -D - -o "$WORK/disc.body" -X POST "$MCP" -H "$JCT" -H "$JACC" \
  -H 'MCP-Protocol-Version: 2026-07-28' -H 'Mcp-Method: server/discover' \
  -d '{"jsonrpc":"2.0","id":7,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}' | tr -d '\r')
disc_ct="$(echo "$disc_hdr" | grep -i '^content-type:' | awk '{print $2}')"
disc_caps=$(jq -c '.result.capabilities | keys' "$WORK/disc.body" 2>/dev/null)
if [ "$(echo "$disc_hdr" | head -1 | awk '{print $2}')" = "200" ] \
   && [ "$disc_ct" = "application/json" ] && [ "$disc_caps" = '["tools"]' ]; then
  pass mcp.11 'server/discover: 200 单 JSON + tools capability'
else
  fail mcp.11 "disc 实得：$(head -1 <<<"$disc_hdr" | awk '{print $2}') CT=$disc_ct caps=$disc_caps"
fi

# 教程 §9：DELETE 带会话 -> 202；旧 session -> 404；DELETE 缺会话 -> 400
del_code=$(code -X DELETE "$MCP" -H "Mcp-Session-Id: $SID" -H 'MCP-Protocol-Version: 2025-11-25')
old_code=$(code -X POST "$MCP" -H "$JCT" -H "$JACC" -H "Mcp-Session-Id: $SID" \
  -H 'MCP-Protocol-Version: 2025-11-25' -d '{"jsonrpc":"2.0","id":8,"method":"tools/list","params":{}}')
no_sid=$(code -X DELETE "$MCP" -H 'MCP-Protocol-Version: 2025-11-25')
[ "$del_code" = "202" ] && [ "$old_code" = "404" ] && [ "$no_sid" = "400" ] \
  && pass mcp.12 'DELETE 会话 202 / 旧 session 404 / 缺 session id 400' \
  || fail mcp.12 "del=$del_code old=$old_code no_sid=$no_sid"

# 教程边界：406（缺 Accept）/ 415（text/plain）/ 400（坏协议版本）
c406=$(code -X POST "$MCP" -H "$JCT" -d '{"jsonrpc":"2.0","id":9,"method":"tools/list","params":{}}')
c415=$(code -X POST "$MCP" -H 'Content-Type: text/plain' -H "$JACC" -d '{}')
c400=$(code -X POST "$MCP" -H "$JCT" -H "$JACC" -H 'MCP-Protocol-Version: 1999-01-01' \
  -d '{"jsonrpc":"2.0","id":10,"method":"tools/list","params":{}}')
[ "$c406" = "406" ] && [ "$c415" = "415" ] && [ "$c400" = "400" ] \
  && pass mcp.13 '协议硬条款 406/415/400' \
  || fail mcp.13 "406=$c406 415=$c415 400=$c400"

# 教程 §10：Host 缺省 loopback-only -> Host: evil.test 403
c403=$(code -X POST "$MCP" -H "$JCT" -H "$JACC" -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: server/discover' -H 'Host: evil.test' \
  -d '{"jsonrpc":"2.0","id":11,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}')
[ "$c403" = "403" ] \
  && pass mcp.14 'Host: evil.test -> 403（缺省 loopback-only）' \
  || fail mcp.14 "实得：$c403"

# ---------- 服务器臂 2：--mcp-allowed-hosts 放行非 loopback Host ----------

rena_stop
rena_start --oag-tools-file "$WORK/tools.ttl" --load "$WORK/seed.ttl" \
  --mcp-allowed-hosts '127.0.0.1,localhost,allowed.test'
c200=$(code -X POST "$MCP" -H "$JCT" -H "$JACC" -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: server/discover' -H 'Host: allowed.test' \
  -d '{"jsonrpc":"2.0","id":12,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}')
[ "$c200" = "200" ] \
  && pass mcp.15 '--mcp-allowed-hosts 放行 Host: allowed.test -> 200' \
  || fail mcp.15 "实得：$c200"

# ---------- 服务器臂 3：--auth Basic 认证 ----------

rena_stop
rena_start --oag-tools-file "$WORK/tools.ttl" --load "$WORK/seed.ttl" --auth 'cc:secret'
c401=$(code "$BASE/dataset/$DS/oag/tools")
c200a=$(code -u cc:secret "$BASE/dataset/$DS/oag/tools")
[ "$c401" = "401" ] && [ "$c200a" = "200" ] \
  && pass mcp.16 '--auth：无凭证 401 / Basic 凭证 200' \
  || fail mcp.16 "401=$c401 200=$c200a"

# ---------- 收尾 ----------

rena_stop
echo
TOTAL=$((PASS_N + FAIL_N))
echo "SMOKE $SLUG $([ $FAIL_N -eq 0 ] && echo PASS || echo FAIL) ($PASS_N/$TOTAL)"
[ $FAIL_N -eq 0 ]
