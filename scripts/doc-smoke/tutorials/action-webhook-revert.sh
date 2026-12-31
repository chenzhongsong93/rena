#!/usr/bin/env bash
# doc-smoke: action-webhook-revert.md —— 教程可执行性实测（批 CE 分片）。
# 断言来源：docs/user-guide/howto/action-webhook-revert.md「验证」段。
# 端口 3154；webhook sink = python 一行 HTTP 接收器（真实出站投递）。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
[ -x "$BIN" ] || { echo "FAIL: $BIN 不存在"; exit 1; }
SLUG="action-webhook"; PORT=3154; HOOK_PORT="${RENA_DOC_SMOKE_HOOK_PORT:-3155}"
WORK="$ROOT/target/doc-smoke/$SLUG"
PASS=0; TOTAL=0
rm -rf "$WORK"; mkdir -p "$WORK"

check() { TOTAL=$((TOTAL+1)); if [ -n "$(echo "$3" | grep -E "$2" || true)" ]; then PASS=$((PASS+1)); echo "  [$1] PASS"; else echo "  [$1] FAIL（期望 /$2/ 实得 [$3]）"; fi; }

# action 定义（含 webhook 声明——loopback 投递）
cat > "$WORK/actions.ttl" <<EOF
PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>
<https://ex.dev/action/WriteVal>
    a rena:ActionType ;
    rena:version 1 ;
    rena:webhook <http://127.0.0.1:$HOOK_PORT/hooks/rena> ;
    rena:updateTemplate "INSERT { ?s <https://ex.dev/ns/val> ?v } WHERE { }" ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:s ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:v ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] .
EOF

# webhook 接收器（python http.server 记录 POST）
cat > "$WORK/sink.py" <<'PYEOF'
import http.server, os, pathlib, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers()
    def do_POST(self):
        n = int(self.headers.get('Content-Length', 0))
        body = self.rfile.read(n).decode()
        open(sys.argv[1], 'a').write(body + "\n")
        self.send_response(200); self.end_headers()
    def log_message(self, *a): pass
server = http.server.HTTPServer(('127.0.0.1', int(sys.argv[2])), H)
pathlib.Path(sys.argv[3]).write_text(str(os.getpid()), encoding='ascii')
server.serve_forever()
PYEOF
PID=""
cleanup() {
  [ -n "$PID" ] && taskkill //F //PID "$PID" >/dev/null 2>&1 || true
  if [ -s "$WORK/sink.pid" ]; then
    taskkill //F //PID "$(cat "$WORK/sink.pid")" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT
python "$WORK/sink.py" "$WORK/hooks.log" "$HOOK_PORT" "$WORK/sink.pid" >"$WORK/sink.log" 2>&1 &
for ((i=0;i<10;i++)); do [ -s "$WORK/sink.pid" ] && break; sleep 1; done
[ -s "$WORK/sink.pid" ] || { echo "FAIL: webhook sink 启动失败"; cat "$WORK/sink.log"; exit 1; }

cat > "$WORK/start.py" <<'PYEOF'
import pathlib, socket, subprocess, sys, time
work = pathlib.Path(sys.argv[2])
# Refuse a pre-existing listener; cleanup ownership comes from Popen, never netstat.
with socket.socket() as probe:
    probe.bind(('127.0.0.1', int(sys.argv[3])))
with (work / 'log').open('wb') as log:
    child = subprocess.Popen([sys.argv[1], 'serve', '--storage', 'disk', '--dir', str(work / 'data'),
        '--port', sys.argv[3], '--actions-file', str(work / 'actions.ttl'),
        '--action-webhook-allowed-host', '127.0.0.1'], stdin=subprocess.DEVNULL,
        stdout=log, stderr=log, creationflags=subprocess.CREATE_NO_WINDOW)
    (work / 'rena.pid').write_text(str(child.pid), encoding='ascii')
    time.sleep(0.5)
    if child.poll() is not None:
        (work / 'rena.pid').unlink()
        raise SystemExit('rena exited during startup')
PYEOF
python "$WORK/start.py" "$BIN" "$WORK" "$PORT" || { echo "FAIL: 启动失败"; exit 1; }
PID="$(cat "$WORK/rena.pid")"
for ((i=0;i<30;i++)); do curl -sf "http://127.0.0.1:$PORT/\$/ping" >/dev/null 2>&1 && break; sleep 1; done
for ((i=0;i<10;i++)); do curl -sf -o /dev/null "http://127.0.0.1:$HOOK_PORT/" && break; sleep 1; done

B="http://127.0.0.1:$PORT/dataset/default"

echo "== 提交 action（触发 webhook）=="
BODY="$(curl -s -X POST "$B/action/WriteVal" -H 'Content-Type: application/json' \
  --data-binary '{"params": {"s": {"@id": "https://ex.dev/o1"}, "v": 42}}')"
EXEC="$(echo "$BODY" | python -c 'import json,sys; print(json.load(sys.stdin)["exec_id"])' 2>/dev/null || echo "")"
[ -n "$EXEC" ] && R=ok || R="bad:$BODY"
check "submit" "ok" "$R"

echo "== webhook 投递到达（独立 sink 进程）=="
HIT=""
for ((i=0;i<15;i++)); do
  [ -s "$WORK/hooks.log" ] && grep -q "$EXEC" "$WORK/hooks.log" 2>/dev/null && HIT=ok && break
  sleep 1
done
check "webhook-delivered" "ok" "${HIT:-miss}"

echo "== revert 撤销 =="
BODY="$(curl -s -X POST "$B/action/revert?exec=$(python -c "import urllib.parse;print(urllib.parse.quote('$EXEC',safe=''))")" )"
echo "$BODY" | grep -q '"reverted":true' && R=ok || R="bad:$BODY"
check "revert" "ok" "$R"

echo "== revert 后数据面零行 =="
BODY="$(curl -s -X POST "$B/query" -H 'Content-Type: application/sparql-query' \
  --data-binary 'SELECT ?s WHERE { ?s <https://ex.dev/ns/val> ?v }')"
echo "$BODY" | grep -qE '"bindings"\s*:\s*\[\s*\]' && R=ok || R="bad:$BODY"
check "reverted-empty" "ok" "$R"

echo "[$SLUG] $PASS/$TOTAL"
[ "$PASS" -eq "$TOTAL" ]
