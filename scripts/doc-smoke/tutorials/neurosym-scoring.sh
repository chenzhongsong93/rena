#!/usr/bin/env bash
# doc-smoke: neurosym-scoring.md —— 教程可执行性实测（批 CD 分片）。
# 断言来源：docs/user-guide/howto/neurosym-scoring.md「逐步实操」与「验证」段逐条「→」。
# 拓扑：实例 A（3142）挂教程自带 scorer.py（3143，教程参考实现逐字落盘实跑）验证
# 教程全部断言（0.9/0.8/0.6/缓存/TTL/kill 故障）；实例 B（3145）挂仓内
# fixtures/p3_provider_server.py（3144）补协议级断言（候选不含 decoy/500/条数不等）。
# 端口段 3142~3145 + 3148（run-to-exit 探针，不监听），绝不占用 3030/3031/3045。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
[ -x "$BIN" ] || { echo "FAIL: $BIN 不存在（先 cargo build --release -p rena）"; exit 1; }
FIXTURE="$ROOT/crates/rena/tests/fixtures/p3_provider_server.py"
[ -f "$FIXTURE" ] || { echo "FAIL: provider fixture 缺失：$FIXTURE"; exit 1; }
PY=python; command -v "$PY" >/dev/null 2>&1 || PY=python3
command -v "$PY" >/dev/null 2>&1 || { echo "SKIP 不可测：python 不存在"; exit 1; }
SLUG="neurosym-scoring"
WORK="$ROOT/target/doc-smoke/$SLUG"
LOG="$WORK/rena.log"
OWNER="$WORK/rena.owner"
RUN_ID="docsmoke-$SLUG-$$"
PASS=0; TOTAL=0
PORT=""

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

jpy() { # $1=python 源（操作 d）；输入 = $WORK/.body
  "$PY" - "$WORK/.body" "$1" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1], encoding="utf-8"))
except Exception as e:
    print("JSON_ERR", e); sys.exit(0)
exec(sys.argv[2])
PY
}

mval() { # $1=metrics 文本 $2=指标前缀 $3/$4=必须包含的 label 片段
  printf '%s' "$1" | awk -v p="$2" -v a="$3" -v b="$4" \
    'index($0, p) == 1 && index($0, a) > 0 && index($0, b) > 0 {print $NF; exit}'
}

# —— rena 进程管理：nohup 三重脱离 + netstat 端口反查原生 PID + owner 文件（绝不按端口盲杀） ——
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

rena_start() { # $@ = serve 之后的参数（PORT/OWNER 先行设置）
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
  log "rena 就绪超时（port=$PORT）"; tail -30 "$LOG" || true; return 1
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

# —— python provider 子进程管理 ——
native_pid_of() { # msys pid -> winpid
  local pid=$1 p ppid pgid winpid rest
  if command -v powershell.exe >/dev/null 2>&1; then
    while read -r p ppid pgid winpid rest; do
      if [ "$p" = "$pid" ] && [[ "$winpid" =~ ^[0-9]+$ ]]; then printf '%s\n' "$winpid"; return 0; fi
    done < <(ps -W -l -p "$pid" 2>/dev/null)
    return 1
  fi
  printf '%s\n' "$pid"
}

kill_child() { # $1=msys pid
  kill "$1" 2>/dev/null || true
  local w; w="$(native_pid_of "$1" 2>/dev/null || true)"
  [ -n "$w" ] && taskkill //F //PID "$w" >/dev/null 2>&1 || true
}

py_start() { # $1=port $2=script；PYTHON 子进程 pid 追加进 CHILD_PIDS
  ( nohup "$PY" "$2" --port "$1" >"$WORK/py-$1.log" 2>&1 </dev/null & printf '%s\n' $! >"$WORK/py-$1.pid" ) >/dev/null 2>&1 </dev/null
  CHILD_PIDS+=("$(cat "$WORK/py-$1.pid")")
  local i
  for ((i=0; i<30; i++)); do
    netstat -ano | awk -v p=":$1" '$2 ~ p"$" && /LISTENING/' | grep -q . && return 0
    sleep 0.5
  done
  log "provider 启动超时（port=$1）"; tail -10 "$WORK/py-$1.log" || true; return 1
}

port_free() { netstat -ano | awk -v p=":$1" '$2 ~ p"$" && /LISTENING/' | grep -q . && return 1 || return 0; }

cleanup() {
  rena_stop || true
  local p
  for p in "${CHILD_PIDS[@]:-}"; do [ -n "$p" ] && kill_child "$p"; done
  local allfree=yes pp
  for pp in 3142 3143 3144 3145; do port_free "$pp" || allfree=no; done
  log "cleanup：端口 3142~3145 空=$allfree"
}
trap cleanup EXIT

score_query() { # $1=model@version → RBODY
  req -G "http://127.0.0.1:$PORT/dataset/default/query" --data-urlencode "query=PREFIX rena: <https://rena.dev/fn#>
SELECT ?node ?rena_score WHERE {
  ?node <urn:demo:kind> <urn:demo:doc> .
  ?node rena:score \"$1\"
} ORDER BY DESC(?rena_score)"
}

rows_desc() { # 解析 .body → "node=score,..."（降序如响应呈现）
  jpy '
rows = d["results"]["bindings"]
print(",".join(r["node"]["value"] + "=" + str(float(r["rena_score"]["value"])) for r in rows))'
}

# ============ 教程步骤 1：教程自带 scorer.py 逐字落盘（教程参考实现即被测物） ============
cat >"$WORK/scorer.py" <<'EOF'
#!/usr/bin/env python3
"""rena scorer provider 最小实现：POST /score → {"scores":[...]}。
启动：python3 scorer.py --port 3101
"""
import argparse, json, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# 关键词权重表——替换成你的真实模型调用即可（ scores 必须 [0,1] 且与候选等长 ）
WEIGHTS = {"sparql": 0.9, "shacl": 0.8, "rdf": 0.6, "graph": 0.4}
BEARER = os.environ.get("SCORER_KEY")  # 可选：设了就校验 Authorization 头

def score(text: str) -> float:
    t = text.lower()
    return round(max((w for kw, w in WEIGHTS.items() if kw in t), default=0.1), 3)

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_a):          # 静默访问日志（生产可自行恢复）
        pass

    def do_POST(self):
        if self.path != "/score":
            self.send_error(404); return
        if BEARER and self.headers.get("Authorization") != f"Bearer {BEARER}":
            self.send_error(401); return
        try:
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
            scores = [score(c.get("text", "")) for c in body.get("candidates", [])]
            out = json.dumps({"scores": scores, "token_usage": len(scores)}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)
        except Exception:
            self.send_error(400)         # 坏 JSON → 4xx，rena 侧按故障处理

if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, required=True)
    ThreadingHTTPServer(("127.0.0.1", p.parse_args().port), Handler).serve_forever()
EOF

# ============ 实例 A：教程主链路（scorer.py 3143 + rena 3142 + score-cache TTL=2s） ============
log "启动教程 scorer.py（3143）与实例 A rena（3142）"
py_start 3143 "$WORK/scorer.py"
PORT=3142; LOG="$WORK/rena-a.log"; OWNER="$WORK/rena-a.owner"
export RENA_PROVIDER_KEY_MY_RERANKER='change-me-in-prod'
rena_start --scorer-provider 'my-reranker=http://127.0.0.1:3143,MAXBATCH=64,TIMEOUTMS=5000' \
  --score-cache --score-cache-ttl-secs 2 --score-cache-entries 50000

req -X POST "http://127.0.0.1:$PORT/dataset/default/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA {
    <urn:demo:doc-sparql> <urn:demo:kind> <urn:demo:doc> .
    <urn:demo:doc-shacl>  <urn:demo:kind> <urn:demo:doc> .
    <urn:demo:doc-rdf>    <urn:demo:kind> <urn:demo:doc> .
    <urn:demo:decoy>      <urn:demo:kind> <urn:demo:other> .
  }'
check NS-01 "播种 3 候选 + 1 非候选（教程步骤 3，候选文本 = IRI 原串）→ 204" 204 "$RCODE"

# 教程步骤 1 自测（provider 协议契约：逐位对应 + token_usage）
req -X POST 'http://127.0.0.1:3143/score' -H 'Content-Type: application/json' \
  -d '{"candidates":[{"text":"learn sparql today"},{"text":"nothing here"}]}'
check NS-02 "provider 自测 → scores=[0.9,0.1]、token_usage=2" "OK" "$(jpy '
ok = d.get("scores") == [0.9, 0.1] and d.get("token_usage") == 2
print("OK" if ok else "BAD:" + json.dumps(d))')"

# 教程步骤 4：模型发现（key 永不回显）
req "http://127.0.0.1:$PORT/\$/neurosym/models"
check NS-03 "models[0]=my-reranker@1 且 key=redacted 且响应不含 key 明文" "OK" "$(jpy '
import sys
raw = open(sys.argv[1], encoding="utf-8").read()
m = d["models"][0]
ok = m["model_id"] == "my-reranker@1" and m["key"] == "redacted" and "change-me-in-prod" not in raw
print("OK" if ok else "BAD:" + raw[:200])')"

# 教程步骤 3：打分查询（降序 0.9/0.8/0.6——候选文本 = IRI 原串含关键词）
score_query 'my-reranker@1'
check NS-04 "打分查询 → 恰 3 行降序 doc-sparql=0.9,doc-shacl=0.8,doc-rdf=0.6" \
  "urn:demo:doc-sparql=0.9,urn:demo:doc-shacl=0.8,urn:demo:doc-rdf=0.6" "$(rows_desc)"

# 教程验证表：缓存命中（重复同查询 → calls_total 不变）
score_query 'my-reranker@1'
A_ROWS="$(rows_desc)"
req "http://127.0.0.1:$PORT/\$/metrics"
check NS-05 "重复同查询（TTL 内）→ calls_total{ok} 仍为 1（纯 cache hit 不计）" "1" \
  "$(mval "$RBODY" 'rena_neurosym_calls_total' 'model="my-reranker@1"' 'status="ok"')"

sleep 2.6
score_query 'my-reranker@1'
B_ROWS="$(rows_desc)"
req "http://127.0.0.1:$PORT/\$/metrics"
check NS-06 "TTL 过期后同查询 → calls_total{ok}=2（真实重请求）且结果一致" "2|1" \
  "$(mval "$RBODY" 'rena_neurosym_calls_total' 'model="my-reranker@1"' 'status="ok"')|$( [ "$A_ROWS" = "$B_ROWS" ] && echo 1 || echo 0)"

# 教程步骤 5：EXPLAIN ANALYZE（score_calls[].cache）
req -G "http://127.0.0.1:$PORT/dataset/default/query" \
  --data-urlencode 'query=PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE { ?node <urn:demo:kind> <urn:demo:doc> . ?node rena:score "my-reranker@1" }' \
  --data-urlencode 'explain=true' --data-urlencode 'analyze=true'
check NS-07 "analyze → score_calls[0]: model/candidates=3/cache 字段在" "OK" "$(jpy '
sc = d["score_calls"][0]
ok = sc["model"] == "my-reranker@1" and sc["candidates"] == 3 and isinstance(sc.get("cache"), dict)
print("OK" if ok else "BAD:" + json.dumps(sc))')"

# 未注册模型 → 400
score_query 'no-such@1'
check NS-08 "未注册模型 no-such@1 → 400" 400 "$RCODE"

# 教程验证表：停掉 provider → 500 + error 计数（先插新候选强制缓存 miss——教程步骤 6 注记）
req -X POST "http://127.0.0.1:$PORT/dataset/default/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA { <urn:demo:doc-graph> <urn:demo:kind> <urn:demo:doc> }'
[ "$RCODE" = 204 ] || log "WARN：插新候选异常（$RCODE）"
kill_child "$(cat "$WORK/py-3143.pid")"
sleep 0.5
score_query 'my-reranker@1'
check NS-09 "停掉 provider 后打分查询（新候选强制 miss）→ 500" 500 "$RCODE"
req "http://127.0.0.1:$PORT/\$/metrics"
check NS-10 "calls_total{status=error}=1（真实失败请求计数）" "1" \
  "$(mval "$RBODY" 'rena_neurosym_calls_total' 'model="my-reranker@1"' 'status="error"')"
rena_stop

# 教程验证表：未知键启动即拒（run-to-exit，端口 3148 不监听）
EXIT_STATUS=0
"$BIN" serve --port 3148 --scorer-provider 'x=http://127.0.0.1:3143,FOO=1' \
  >"$WORK/exit.log" 2>&1 </dev/null &
exit_pid=$!
for ((i=0; i<60; i++)); do kill -0 "$exit_pid" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$exit_pid" 2>/dev/null; then kill -9 "$exit_pid" 2>/dev/null || true; wait "$exit_pid" 2>/dev/null || true; EXIT_STATUS="RUNNING"
else wait "$exit_pid" 2>/dev/null || EXIT_STATUS=$?; fi
nz=no; [ "$EXIT_STATUS" != "0" ] && [ "$EXIT_STATUS" != "RUNNING" ] && nz=yes
grep -q 'FOO' "$WORK/exit.log" && f=yes || f=no
check NS-11 "--scorer-provider 'x=...,FOO=1' 启动 → 非零退出 + FOO 指认" "yes+yes" "$nz+$f"

# ============ 实例 B：fixtures provider（协议级 fail-closed + 候选流证据） ============
log "启动 fixtures provider（3144）与实例 B rena（3145）"
py_start 3144 "$FIXTURE"
PORT=3145; LOG="$WORK/rena-b.log"; OWNER="$WORK/rena-b.owner"
rena_start --scorer-provider 'fixture=http://127.0.0.1:3144,TIMEOUTMS=5000'

req -X POST "http://127.0.0.1:$PORT/dataset/default/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA {
    <urn:demo:n1> <urn:demo:kind> <urn:demo:doc> ; <urn:demo:title> "learn sparql today" .
    <urn:demo:n2> <urn:demo:kind> <urn:demo:doc> ; <urn:demo:title> "shacl validation guide" .
    <urn:demo:n3> <urn:demo:kind> <urn:demo:doc> ; <urn:demo:title> "rdf graph basics" .
    <urn:demo:decoy> <urn:demo:kind> <urn:demo:other> .
  }'
check NS-12 "实例 B 播种同构数据 → 204" 204 "$RCODE"

score_query 'fixture@1'
check NS-13 "fixtures 打分 → 3 行降序 n2=0.95,n3=0.55,n1=0.15" \
  "urn:demo:n2=0.95,urn:demo:n3=0.55,urn:demo:n1=0.15" "$(rows_desc)"

# ScorePipe 候选流证据：scorer 请求的 candidates 只含 3 条、不含 decoy
req 'http://127.0.0.1:3144/stats'
check NS-14 "/stats：score_requests=1 且 candidates 恰 3 条且无 decoy" "OK" "$(jpy '
texts = [c["text"] for c in d["last_score"]["body"]["candidates"]]
ok = d["score_requests"] == 1 and len(texts) == 3 and "urn:demo:decoy" not in texts
print("OK" if ok else "BAD:" + json.dumps(texts))')"

# provider 500 → 查询 500（fail-closed，不静默）
req -X POST 'http://127.0.0.1:3144/control' -H 'Content-Type: application/json' -d '{"mode":"500"}'
[ "$RCODE" = 200 ] || log "WARN：control 500 设置异常（$RCODE）"
score_query 'fixture@1'
hit=no; printf '%s' "$RBODY" | grep -q -e '500' -e 'provider' && hit=yes
check NS-15 "provider 返回 500 → 查询 500 且报错指认" "500+yes" "$RCODE+$hit"

# 条数不等 → 500
req -X POST 'http://127.0.0.1:3144/control' -H 'Content-Type: application/json' -d '{"mode":"count_mismatch"}'
[ "$RCODE" = 200 ] || log "WARN：control count_mismatch 设置异常（$RCODE）"
score_query 'fixture@1'
hit=no; printf '%s' "$RBODY" | grep -q -e 'count' -e 'expected' && hit=yes
check NS-16 "scores 条数 ≠ candidates 条数 → 查询 500 且报错指认" "500+yes" "$RCODE+$hit"

req "http://127.0.0.1:$PORT/\$/metrics"
check NS-17 "metrics：fixture@1 ok=1、error=2（真实请求计数）" "1|2" \
  "$(mval "$RBODY" 'rena_neurosym_calls_total' 'model="fixture@1"' 'status="ok"')|$(mval "$RBODY" 'rena_neurosym_calls_total' 'model="fixture@1"' 'status="error"')"

rena_stop

if [ "$PASS" -eq "$TOTAL" ]; then echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"; exit 0
else echo "SMOKE $SLUG FAIL ($PASS/$TOTAL)"; exit 1; fi
