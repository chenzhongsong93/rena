#!/usr/bin/env bash
# doc-smoke: docs/user-guide/howto/agent-memory.md —— 教程「逐步实操/验证」段断言实测。
# 端口 3112（本组专属 3111~3119）；disk 引擎（快照钉扎/resume/审计持久化语义）；
# 产物落 target/doc-smoke/agent-memory/。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost
export no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG=agent-memory
PORT=3112
BASE="http://127.0.0.1:$PORT"
DS=default
WORK="$ROOT/target/doc-smoke/$SLUG"
LOG="$WORK/rena.log"
OWNER="$WORK/rena.owner"
DATA="$WORK/disk-data"
mkdir -p "$WORK"

PASS_N=0
FAIL_N=0
pass() { PASS_N=$((PASS_N+1)); echo "  [$1] PASS  $2"; }
fail() { FAIL_N=$((FAIL_N+1)); echo "  [$1] FAIL  $2"; }
http() { curl -sS "$@"; }
code() { curl -sS -o /dev/null -w '%{http_code}' "$@"; }

# ---------- 进程管理（形态抄 scripts/by-stream-e2e.sh） ----------

listen_pid() { netstat -ano | awk -v p=":$1\$" '$2 ~ p && /LISTENING/ {print $NF; exit}' | tr -d '\r'; }

assert_owned_rena() {
  local pid=$1 cmdline
  cmdline="$(powershell.exe -NoProfile -NonInteractive -Command \
    "(Get-CimInstance Win32_Process -Filter \"ProcessId = $pid\").CommandLine" 2>/dev/null | tr -d '\r')"
  local cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  [[ "${cmdline,,}" =~ $cmd_re ]] || { echo "PID $pid 非 rena（cmdline=$cmdline）"; return 1; }
}

rena_start() {
  rm -f "$OWNER"
  ( cd "$ROOT" || exit 1
    nohup "$BIN" serve --port "$PORT" --storage disk --dir "$DATA" --dataset-name "$DS" \
      >"$LOG" 2>&1 </dev/null &
    printf '%s\n' $! > "$WORK/rena.pid.tmp"
  ) >/dev/null 2>&1 </dev/null
  rm -f "$WORK/rena.pid.tmp"
  local pid="" i
  for ((i=0; i<30; i++)); do pid="$(listen_pid "$PORT")"; [ -n "$pid" ] && break; sleep 1; done
  [ -n "$pid" ] || { echo "错误：rena 未在端口 $PORT 监听"; tail -20 "$LOG"; return 1; }
  assert_owned_rena "$pid"
  printf 'pid=%s\n' "$pid" > "$OWNER"
  for ((i=0; i<30; i++)); do http -o /dev/null "$BASE/\$/ping" 2>/dev/null && return 0; sleep 1; done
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

# ---------- 业务小件 ----------

A="$BASE/dataset/$DS/agent"
# 注意：Git Bash/MSYS 向原生 curl.exe 传非 ASCII 命令行参数会按控制台代码页
# 改写（UTF-8 中文 → 服务端「invalid unicode code point」400）——含中文的
# JSON body 一律走临时文件 --data-binary @file（字节保真，等价 Linux 行为）。
post_json() { # $1=url $2=JSON 文本（经文件转发）
  printf '%s' "$2" > "$WORK/req.json"
  http -X POST "$1" -H 'Content-Type: application/json' --data-binary @"$WORK/req.json"
}
gsp_post() { # $1 = Turtle
  http -X POST "$BASE/dataset/$DS/data?default" -H 'Content-Type: text/turtle' --data-binary "$1"
}
ctx() { # $1=sid $2=seed
  http "$A/memory/context?sessionId=$1&seed=$2&depth=1&limit=100"
}
count_n() { # SPARQL -> 数值（查询别名 ?n）
  http -X POST "$BASE/dataset/$DS/sparql" -H 'Content-Type: application/sparql-query' \
    -H 'Accept: application/sparql-results+json' --data-binary "$1" \
    | jq -r '.results.bindings[0].n.value'
}
SEMANTIC='<urn:rena:agent:default:semantic>'
TEMPORAL='<urn:rena:agent:default:temporal>'
AUDIT='<urn:rena:agent:default:audit>'
AGENT='https://rena.dev/agent#'

# ---------- 服务器臂 1：disk 基线 ----------

rm -rf "$DATA"
rena_start

[ "$(http "$BASE/\$/health" | jq -r .status)" = "ok" ] \
  && pass mem.1 '/$/health -> status=ok' \
  || fail mem.1 "health 实得：$(http "$BASE/\$/health" | head -c 120)"

# 教程 §2：GSP 预置 -> 200
c=$(code -X POST "$BASE/dataset/$DS/data?default" -H 'Content-Type: text/turtle' \
  --data-binary '<urn:t:before> <urn:t:edge> <urn:t:visible> .')
[ "$c" = "200" ] \
  && pass mem.2 'GSP POST 默认图 -> 200' \
  || fail mem.2 "GSP POST 实得：$c"

# 教程 §3：开会话 -> 201 + agentId + snapshotVersion
opened="$(post_json "$A/sessions" '{"agentId":"explorer"}')"
SID=$(echo "$opened" | jq -r .sessionId)
REC=$(echo "$opened" | jq -r .snapshotVersion)
if [ "$(echo "$opened" | jq -r .agentId)" = "explorer" ] && [ -n "$SID" ] && [ "$SID" != "null" ] \
   && echo "$opened" | jq -e .snapshotVersion >/dev/null && echo "$opened" | jq -e .createdAt >/dev/null; then
  pass mem.3 'POST sessions -> 201 {sessionId,agentId,snapshotVersion,createdAt}'
else
  fail mem.3 "open 实得：$(echo "$opened" | head -c 200)"
fi

# 教程 §3：GET 会话元数据五字段一致
meta="$(http "$A/sessions/$SID")"
[ "$(echo "$meta" | jq -r .dataset)" = "$DS" ] \
  && [ "$(echo "$meta" | jq -r .snapshotVersion)" = "$REC" ] \
  && echo "$meta" | jq -e .refreshedAt >/dev/null \
  && pass mem.4 'GET session：dataset/snapshotVersion/refreshedAt 一致' \
  || fail mem.4 "meta 实得：$(echo "$meta" | head -c 200)"

# 教程 §4：context 可见开启前数据
nodes=$(ctx "$SID" urn:t:before | jq -c '.nodes | join(",")')
[[ "$nodes" == *'<urn:t:visible>'* ]] \
  && pass mem.5 'context seed=urn:t:before 含 <urn:t:visible>' \
  || fail mem.5 "nodes 实得：$nodes"

# 教程 §4：外部写后会话冻结（看不见 urn:t:hidden-until-refresh）
gsp_post '<urn:t:after> <urn:t:edge> <urn:t:hidden-until-refresh> .' >/dev/null
frozen=$(ctx "$SID" urn:t:after | jq -c '.nodes | join(",")')
[[ "$frozen" != *'<urn:t:hidden-until-refresh>'* ]] \
  && pass mem.6 '钉扎快照冻结：外部写后 context 不可见' \
  || fail mem.6 "nodes 实得：$frozen"

# 教程 §5：refresh -> snapshotVersion 推进 + 新数据可见
refreshed="$(post_json "$A/sessions/$SID/refresh" '{}')"
NEWV=$(echo "$refreshed" | jq -r .snapshotVersion)
[ "$NEWV" -gt "$REC" ] 2>/dev/null \
  && pass mem.7 "refresh snapshotVersion 推进（$REC -> $NEWV）" \
  || fail mem.7 "refresh 实得：$(echo "$refreshed" | head -c 160)"
current=$(ctx "$SID" urn:t:after | jq -c '.nodes | join(",")')
[[ "$current" == *'<urn:t:hidden-until-refresh>'* ]] \
  && pass mem.8 'refresh 后 context 可见外部写' \
  || fail mem.8 "nodes 实得：$current"

# 教程 §6：draft -> 201 + draftGraph 布局精确 + count=3
draft="$(post_json "$A/memory/draft" '{"sessionId":"'"$SID"'","commandId":"c1","turtle":"<urn:t:subject> <urn:t:knows> <urn:t:one> .\n<urn:t:subject> <urn:t:knows> <urn:t:two> .\n<urn:t:subject> <urn:t:name> \"demo\" ."}')"
DG=$(echo "$draft" | jq -r .draftGraph)
if [ "$DG" = "urn:rena:agent:default:draft:explorer:c1" ] && [ "$(echo "$draft" | jq -r .count)" = "3" ]; then
  pass mem.9 'draft -> draftGraph 布局精确 + count=3'
else
  fail mem.9 "draft 实得：$(echo "$draft" | head -c 200)"
fi

# 教程验证段：空 draft promote -> 400 + semantic/CommitRecord 不落账
empty_code=$(code -X POST "$A/promote" -H 'Content-Type: application/json' \
  -d '{"sessionId":"'"$SID"'","draftGraph":"urn:rena:agent:default:draft:writer:empty-0","summary":"empty draft must fail"}')
empty_sem=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $SEMANTIC { ?s ?p ?o } }")
empty_cr=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $AUDIT { ?r a <${AGENT}CommitRecord> } }")
[ "$empty_code" = "400" ] && [ "$empty_sem" = "0" ] && [ "$empty_cr" = "0" ] \
  && pass mem.10 '空 draft promote -> 400 且 semantic/CommitRecord 零落账' \
  || fail mem.10 "code=$empty_code semantic=$empty_sem commitRecord=$empty_cr"

# 教程 §7：promote submit -> 201 pending
prop="$(post_json "$A/promote" '{"sessionId":"'"$SID"'","draftGraph":"'"$DG"'","summary":"首批关系抽取"}')"
PID=$(echo "$prop" | jq -r .proposalId)
[ "$(echo "$prop" | jq -r .state)" = "pending" ] && [ -n "$PID" ] && [ "$PID" != "null" ] \
  && pass mem.11 'promote submit -> 201 {proposalId, state=pending}' \
  || fail mem.11 "submit 实得：$(echo "$prop" | head -c 200)"

# 教程 §8：modify 已移除 -> 400 + 文案；proposal 仍 pending
mod_code=$(code -X POST "$A/proposals/$PID/review" -H 'Content-Type: application/json' \
  -d '{"decision":"modify","removeTurtle":"<urn:t:subject> <urn:t:knows> <urn:t:two> ."}')
mod_body=$(http -X POST "$A/proposals/$PID/review" -H 'Content-Type: application/json' \
  -d '{"decision":"modify","removeTurtle":"<urn:t:subject> <urn:t:knows> <urn:t:two> ."}' || true)
pending_has=$(http "$A/proposals?state=pending" | jq -c --arg p "$PID" '[.proposals[] | select(.proposalId == $p)] | length')
if [ "$mod_code" = "400" ] && [[ "$mod_body" == *modify\ 已移除* ]] && [ "$pending_has" = "1" ]; then
  pass mem.12 'modify -> 400（文案指认等价工作流）+ proposal 仍 pending'
else
  fail mem.12 "code=$mod_code body=${mod_body:0:120} pending_has=$pending_has"
fi

# 教程验证段：modify 失败零副作用（semantic/temporal/CommitRecord 全 0）
m_sem=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $SEMANTIC { ?s ?p ?o } }")
m_tmp=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $TEMPORAL { ?s ?p ?o } }")
m_cr=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $AUDIT { ?r a <${AGENT}CommitRecord> } }")
[ "$m_sem" = "0" ] && [ "$m_tmp" = "0" ] && [ "$m_cr" = "0" ] \
  && pass mem.13 'modify 400 零副作用（semantic/temporal/CommitRecord=0）' \
  || fail mem.13 "sem=$m_sem temporal=$m_tmp commitRecord=$m_cr"

# 教程 §8：approve -> 200 {state=Executed, tripleCount=3}
review="$(post_json "$A/proposals/$PID/review" '{"decision":"approve","by":"human-reviewer"}')"
[ "$(echo "$review" | jq -r .state)" = "Executed" ] && [ "$(echo "$review" | jq -r .tripleCount)" = "3" ] \
  && pass mem.14 'approve -> state=Executed + tripleCount=3' \
  || fail mem.14 "review 实得：$(echo "$review" | head -c 200)"

# 教程 §9：审计三图
r_sem=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $SEMANTIC { ?s ?p ?o } }")
r_tmp=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $TEMPORAL { ?s <${AGENT}recordedAt> ?t } }")
r_cr=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $AUDIT { ?r a <${AGENT}CommitRecord> ; <${AGENT}proposal> <$PID> } }")
[ "$r_sem" = "3" ] && [ "$r_tmp" = "3" ] && [ "$r_cr" = "1" ] \
  && pass mem.15 'semantic=3 / temporal recordedAt=3 / CommitRecord=1' \
  || fail mem.15 "sem=$r_sem temporal=$r_tmp commitRecord=$r_cr"

r_oag=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> { ?c <https://rena.dev/oag#tool> \"agent-draft\" ; <https://rena.dev/oag#callStatus> \"ok\" } }")
[ "$r_oag" = "1" ] \
  && pass mem.16 'OAG 审计 tool=agent-draft callStatus=ok 计数=1' \
  || fail mem.16 "OAG audit 实得：$r_oag"

# 教程边界：已决 proposal 再 review -> 409
c409=$(code -X POST "$A/proposals/$PID/review" -H 'Content-Type: application/json' -d '{"decision":"approve"}')
[ "$c409" = "409" ] \
  && pass mem.17 '已决 proposal 再 review -> 409' \
  || fail mem.17 "实得：$c409"

# 教程 §8：reject 形态（reason 必填，中文经文件保真）-> 200 state=Rejected
prop2="$(post_json "$A/promote" '{"sessionId":"'"$SID"'","draftGraph":"'"$DG"'","summary":"second"}')"
PID2=$(echo "$prop2" | jq -r .proposalId)
reject="$(post_json "$A/proposals/$PID2/review" '{"decision":"reject","by":"human-reviewer","reason":"来源不可靠"}')"
[ "$(echo "$reject" | jq -r .state)" = "Rejected" ] && [ "$(echo "$reject" | jq -r .tripleCount)" = "0" ] \
  && pass mem.18 'reject（reason 必填）-> state=Rejected + tripleCount=0' \
  || fail mem.18 "reject 实得：$(echo "$reject" | head -c 200)"

# ---------- 重启臂 1：无外部写 resume -> drift=null ----------

res_open="$(post_json "$A/sessions" '{"agentId":"restart-agent"}')"
RID=$(echo "$res_open" | jq -r .sessionId)
V0=$(echo "$res_open" | jq -r .snapshotVersion)
[ -n "$RID" ] && [ "$RID" != "null" ] \
  && pass mem.19 '开 restart-agent 会话（记录 snapshotVersion）' \
  || fail mem.19 "open 实得：$(echo "$res_open" | head -c 200)"

rena_stop
rena_start
resumed="$(post_json "$A/sessions/$RID/resume" '{}')"
ok_resumed=$(echo "$resumed" | jq -r .resumed)
ok_ver=$(echo "$resumed" | jq -r .snapshotVersion)
ok_drift=$(echo "$resumed" | jq -c .drift)
[ "$ok_resumed" = "true" ] && [ "$ok_ver" = "$V0" ] && [ "$ok_drift" = "null" ] \
  && pass mem.20 "重启后 resume：resumed=true + 版本=$V0 + drift=null" \
  || fail mem.20 "resume 实得：resumed=$ok_resumed ver=$ok_ver drift=$ok_drift"

# ---------- 重启臂 2：外部写制造漂移 -> drift={recorded,current} ----------

gsp_post '<urn:t:drift> <urn:t:edge> <urn:t:new-world> .' >/dev/null
CUR=$(http "$BASE/dataset/$DS/version" | jq -r .committedVersion)
echo "  [info] committedVersion=$CUR（漂移锚）"

rena_stop
rena_start
drifted="$(post_json "$A/sessions/$RID/resume" '{}')"
d_res=$(echo "$drifted" | jq -r .resumed)
d_rec=$(echo "$drifted" | jq -r .drift.recorded)
d_cur=$(echo "$drifted" | jq -r .drift.current)
[ "$d_res" = "true" ] && [ "$d_rec" = "$V0" ] && [ "$d_cur" = "$CUR" ] \
  && pass mem.21 "二次重启 resume：drift={recorded=$V0, current=$CUR} 精确" \
  || fail mem.21 "resume 实得：resumed=$d_res recorded=$d_rec current=$d_cur"

# 教程验证段：重启持久（proposals state=executed + 计数不变）
persist=$(http "$A/proposals?state=all" | jq -c --arg p "$PID" \
  '[.proposals[] | select(.proposalId == $p) | {state, tripleCount}] | .[0]')
p_sem=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $SEMANTIC { ?s ?p ?o } }")
p_cr=$(count_n "SELECT (COUNT(*) AS ?n) WHERE { GRAPH $AUDIT { ?r a <${AGENT}CommitRecord> } }")
[ "$persist" = '{"state":"executed","tripleCount":3}' ] && [ "$p_sem" = "3" ] && [ "$p_cr" = "1" ] \
  && pass mem.22 '重启持久：proposal executed/3 + semantic=3 + CommitRecord=1' \
  || fail mem.22 "persist=$persist sem=$p_sem cr=$p_cr"

# 教程 §11：DELETE 会话 -> 204；GET -> 404
del_code=$(code -X DELETE "$A/sessions/$RID")
get_after=$(code "$A/sessions/$RID")
[ "$del_code" = "204" ] && [ "$get_after" = "404" ] \
  && pass mem.23 'DELETE 会话 204 + GET 404' \
  || fail mem.23 "del=$del_code get=$get_after"

# ---------- 收尾 ----------

rena_stop
echo
TOTAL=$((PASS_N + FAIL_N))
echo "SMOKE $SLUG $([ $FAIL_N -eq 0 ] && echo PASS || echo FAIL) ($PASS_N/$TOTAL)"
[ $FAIL_N -eq 0 ]
