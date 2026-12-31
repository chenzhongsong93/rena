#!/usr/bin/env bash
# doc-smoke: docs/user-guide/howto/websocket-streaming.md —— 教程「逐步实操/验证」段断言实测。
# 端口 3113（本组专属 3111~3119）；产物落 target/doc-smoke/websocket-streaming/。
# WS 客户端 = Python 标准库自实现（RFC 6455 最小面：upgrade + 掩码二进制帧 +
# close 帧解析）——零第三方依赖；rena 帧协议与教程 ws_demo.py 逐字同构。
set -euo pipefail
# Bash 按 UTF-8 收集 RES 行；Windows Python 默认 CP936 会让 grep 误判二进制。
export PYTHONIOENCODING=utf-8
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost
export no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG=websocket-streaming
PORT=3113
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

# ---------- 进程管理（形态抄 scripts/by-stream-e2e.sh） ----------

listen_pid() { netstat -ano | awk -v p=":$1\$" '$2 ~ p && /LISTENING/ {print $NF; exit}' | tr -d '\r'; }

assert_owned_rena() {
  local pid=$1 cmdline
  cmdline="$(powershell.exe -NoProfile -NonInteractive -Command \
    "(Get-CimInstance Win32_Process -Filter \"ProcessId = $pid\").CommandLine" 2>/dev/null | tr -d '\r')"
  local cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  [[ "${cmdline,,}" =~ $cmd_re ]] || { echo "PID $pid 非 rena（cmdline=$cmdline）"; return 1; }
}

rena_start() { # $@ = serve 额外参数（追加在固定 seed 装载之后）
  rm -f "$OWNER"
  ( cd "$ROOT" || exit 1
    nohup "$BIN" serve --port "$PORT" --storage memory --dataset-name "$DS" \
      --load "$WORK/seed.ttl" "$@" >"$LOG" 2>&1 </dev/null &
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

# ---------- fixture（教程 §1 原文） ----------

cat > "$WORK/seed.ttl" <<'EOF'
<urn:t:a> <https://ex.dev/ns/label> "alpha" .
<urn:t:a> <https://ex.dev/ns/next> <urn:t:b> .
<urn:t:b> <https://ex.dev/ns/next> <urn:t:c> .
<urn:t:c> <https://ex.dev/ns/label> "charlie" .
EOF

# ---------- Python：共享 WS 客户端模块（stdlib） ----------

cat > "$WORK/ws_client.py" <<'PYEOF'
"""RFC 6455 最小客户端 + rena 二进制帧协议（与教程 ws_demo.py 同构）。"""
import base64
import json
import os
import socket
import struct

MAGIC, TYPE_REQUEST, TYPE_RESPONSE, TYPE_ERROR, HEADER_LEN = 0x524E, 0x01, 0x02, 0x03, 15


class WS:
    def __init__(self, port, path="/dataset/default/agent/stream", headers=None, host="127.0.0.1"):
        self.sock = socket.create_connection((host, port), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        req = (
            f"GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\n"
            "Upgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
        )
        for h in headers or []:
            req += h + "\r\n"
        self.sock.sendall((req + "\r\n").encode())
        self.buf = b""
        head = self._read_until(b"\r\n\r\n")
        self.status = int(head.split(b"\r\n")[0].split()[1])
        if self.status != 101:
            raise ConnectionError(f"upgrade rejected: HTTP {self.status}")

    def _read_until(self, sep):
        while sep not in self.buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise ConnectionError("closed during handshake")
            self.buf += chunk
        out, _, self.buf = self.buf.partition(sep)
        return out + sep

    def _read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("eof")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def _send_frame(self, opcode, payload):
        mask = os.urandom(4)
        header = bytes([0x80 | opcode])
        n = len(payload)
        if n < 126:
            header += bytes([0x80 | n])
        elif n < 65536:
            header += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            header += bytes([0x80 | 127]) + struct.pack(">Q", n)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(header + mask + masked)

    def send_binary(self, payload):
        self._send_frame(0x2, payload)

    def send_text(self, text):
        self._send_frame(0x1, text.encode())

    def recv_message(self, timeout=10):
        self.sock.settimeout(timeout)
        while True:
            b1, b2 = self._read_exact(2)
            opcode = b1 & 0x0F
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack(">H", self._read_exact(2))[0]
            elif length == 127:
                length = struct.unpack(">Q", self._read_exact(8))[0]
            mask = self._read_exact(4) if b2 & 0x80 else None
            payload = self._read_exact(length)
            if mask:
                payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            if opcode == 0x9:  # 协议 Ping -> 自动 Pong
                self._send_frame(0xA, payload)
                continue
            return opcode, payload

    def close(self):
        try:
            self._send_frame(0x8, struct.pack(">H", 1000))
        except OSError:
            pass
        self.sock.close()


def encode(txid, payload):
    body = json.dumps(payload, separators=(",", ":")).encode()
    return struct.pack(">HBQI", MAGIC, TYPE_REQUEST, txid, len(body)) + body


def decode(frame):
    assert len(frame) >= HEADER_LEN, f"帧截断 {len(frame)}"
    magic, ftype, txid, length = struct.unpack(">HBQI", frame[:HEADER_LEN])
    assert magic == MAGIC, f"magic 0x{magic:04X}"
    payload = frame[HEADER_LEN : HEADER_LEN + length]
    assert len(payload) == length, "帧长度不符"
    return ftype, txid, json.loads(payload)


def request(ws, txid, payload):
    ws.send_binary(encode(txid, payload))
    opcode, payload_bytes = ws.recv_message()
    return decode(payload_bytes)


def close_code(payload):
    return struct.unpack(">H", payload[:2])[0]
PYEOF

# ---------- Python：主断言相位（无 auth） ----------
# 输出协议：`RES|<id>|PASS|<desc>` / `RES|<id>|FAIL|<desc>|actual=<...>`

cat > "$WORK/ws_main.py" <<'PYEOF'
import json
import sys

from ws_client import TYPE_ERROR, TYPE_RESPONSE, WS, close_code, decode, request

PORT = int(sys.argv[1])
OUT = sys.argv[2]
results = []


def resok(cid, desc, cond, actual=""):
    results.append((cid, "PASS" if cond else "FAIL", desc, actual))


ws = WS(PORT)
try:
    # ws.1 ping -> Response 0x02 / txid 回带 / pong=true / serverTimeMs
    ftype, txid, body = request(ws, 1, {"op": "ping"})
    resok("ws.1", "ping: type=0x02 txid=1 pong=true",
          ftype == TYPE_RESPONSE and txid == 1 and body.get("pong") is True
          and isinstance(body.get("serverTimeMs"), int),
          f"type=0x{ftype:02X} txid={txid} body={body}")

    # ws.2 neighborhood depth=1：节点集合精确 + 边恰 2 条 + truncated=false
    ftype, txid, body = request(ws, 2, {"op": "neighborhood", "seed": "urn:t:a", "depth": 1, "limit": 100})
    nodes = set(body.get("nodes", []))
    edges = body.get("edges", [])
    want_nodes = {"<urn:t:a>", "<urn:t:b>", '"alpha"'}
    want_edges = [
        ["<urn:t:a>", "<https://ex.dev/ns/label>", '"alpha"'],
        ["<urn:t:a>", "<https://ex.dev/ns/next>", "<urn:t:b>"],
    ]
    resok("ws.2", "neighborhood: nodes/edges 精确 + truncated=false",
          ftype == TYPE_RESPONSE and txid == 2 and nodes == want_nodes
          and len(edges) == 2 and all(e in edges for e in want_edges)
          and body.get("truncated") is False,
          f"nodes={sorted(nodes)} edges={edges} truncated={body.get('truncated')}")
    with open(OUT, "w", encoding="utf-8") as fh:
        json.dump(body, fh, ensure_ascii=False)

    # ws.3 payload 级错误：depth=9 -> invalid_params
    ftype, txid, body = request(ws, 3, {"op": "neighborhood", "seed": "urn:t:a", "depth": 9})
    resok("ws.3", "depth=9 -> Error invalid_params（payload 级）",
          ftype == TYPE_ERROR and txid == 3 and body.get("code") == "invalid_params"
          and "depth must be <= 3" in body.get("message", ""),
          f"type=0x{ftype:02X} txid={txid} body={body}")

    # ws.4 payload 错不断链：随后 ping 正常
    ftype, txid, body = request(ws, 4, {"op": "ping"})
    resok("ws.4", "payload 错后连接可续：ping 仍响应",
          ftype == TYPE_RESPONSE and txid == 4 and body.get("pong") is True,
          f"type=0x{ftype:02X} txid={txid}")

    # ws.5 未知 op -> unknown_op（连接可续）
    ftype, txid, body = request(ws, 5, {"op": "unknown"})
    ok5 = ftype == TYPE_ERROR and txid == 5 and body.get("code") == "unknown_op"
    ftype, txid, body = request(ws, 6, {"op": "ping"})
    resok("ws.5", "未知 op -> Error unknown_op 且连接未断（ping 续航）",
          ok5 and ftype == TYPE_RESPONSE and txid == 6 and body.get("pong") is True,
          f"first={'ok' if ok5 else 'bad'} then type=0x{ftype:02X} txid={txid}")
finally:
    ws.close()

# ws.6 坏 magic -> Error protocol + close(1003)
bad = WS(PORT)
try:
    frame = bytearray(__import__("ws_client").encode(9, {"op": "ping"}))
    frame[0] = 0x00
    bad.send_binary(bytes(frame))
    _, err_frame = bad.recv_message()
    ftype, _, body = decode(err_frame)
    opcode, close_payload = bad.recv_message()
    resok("ws.6", "坏 magic -> Error protocol + close(1003)",
          ftype == TYPE_ERROR and body.get("code") == "protocol"
          and opcode == 0x8 and close_code(close_payload) == 1003,
          f"type=0x{ftype:02X} body={body} close=0x{opcode:02X}/{close_payload!r}")
finally:
    bad.close()

# ws.7 文本帧 -> Error protocol（binary frames only）+ close(1003)
txt = WS(PORT)
try:
    txt.send_text("not-binary")
    _, err_frame = txt.recv_message()
    ftype, _, body = decode(err_frame)
    opcode, close_payload = txt.recv_message()
    resok("ws.7", "文本帧 -> Error protocol binary frames only + close(1003)",
          ftype == TYPE_ERROR and body.get("code") == "protocol"
          and "binary frames only" in body.get("message", "")
          and opcode == 0x8 and close_code(close_payload) == 1003,
          f"type=0x{ftype:02X} body={body} close=0x{opcode:02X}")
finally:
    txt.close()

for cid, st, desc, actual in results:
    suffix = "" if st == "PASS" else f"|actual={actual}"
    print(f"RES|{cid}|{st}|{desc}{suffix}")
sys.exit(1 if any(s == "FAIL" for _, s, _, _ in results) else 0)
PYEOF

# ---------- Python：auth 相位 ----------

cat > "$WORK/ws_auth.py" <<'PYEOF'
import base64
import sys

from ws_client import TYPE_RESPONSE, WS, request

PORT = int(sys.argv[1])

# ws.9 无凭证 upgrade -> HTTP 401（连接被 auth 层拒绝）
try:
    WS(PORT)
    print("RES|ws.9|FAIL|无凭证 upgrade 意外成功（期望 401）")
    sys.exit(1)
except ConnectionError as e:
    if "HTTP 401" in str(e):
        print("RES|ws.9|PASS|无凭证 upgrade -> HTTP 401")
    else:
        print(f"RES|ws.9|FAIL|无凭证 upgrade 异常非 401：{e}")
        sys.exit(1)

# ws.10 Basic 凭证 -> 握手成功 + ping 正常
token = base64.b64encode(b"demo:secret").decode()
ws = WS(PORT, headers=[f"Authorization: Basic {token}"])
try:
    ftype, txid, body = request(ws, 88, {"op": "ping"})
    ok = ftype == TYPE_RESPONSE and txid == 88 and body.get("pong") is True
    print(("RES|ws.10|PASS|Basic 凭证 upgrade + ping 正常" if ok
           else f"RES|ws.10|FAIL|type=0x{ftype:02X} txid={txid} body={body}"))
    sys.exit(0 if ok else 1)
finally:
    ws.close()
PYEOF

collect() { # $1 = py 输出文件（RES 行转 pass/fail 记账）
  while IFS='|' read -r _ cid st rest; do
    [ "$st" = "PASS" ] && pass "$cid" "$rest" || fail "$cid" "$rest"
  done < <(grep '^RES|' "$1")
}

# ---------- 服务器臂 1：无 auth ----------

rena_start

[ "$(http "$BASE/\$/health" | jq -r .status)" = "ok" ] \
  && pass ws.0 '/$/health -> status=ok' \
  || fail ws.0 "health 实得：$(http "$BASE/\$/health" | head -c 120)"

set +e
( cd "$WORK" && python ws_main.py "$PORT" "$WORK/ws_nbhd.json" ) > "$WORK/py1.out" 2>&1
pyrc=$?
set -e
cat "$WORK/py1.out"
collect "$WORK/py1.out"
[ $pyrc -eq 0 ] || fail ws.py "ws_main.py 退出码 $pyrc"

# 教程验证段：HTTP context（refresh 至最新）与 WS neighborhood 归一化逐字段相等
SID=$(http -X POST "$BASE/dataset/$DS/agent/sessions" -H 'Content-Type: application/json' \
  -d '{"agentId":"smoke"}' | jq -r .sessionId)
http -X POST "$BASE/dataset/$DS/agent/sessions/$SID/refresh" -H 'Content-Type: application/json' -d '{}' >/dev/null
http "$BASE/dataset/$DS/agent/memory/context?sessionId=$SID&seed=urn:t:a&depth=1&limit=100" > "$WORK/http_ctx.json"
http -X DELETE "$BASE/dataset/$DS/agent/sessions/$SID" -o /dev/null
norm() { jq -c '{nodes: (.nodes|sort), edges: (.edges|sort), truncated}'; }
if [ "$(norm < "$WORK/ws_nbhd.json")" = "$(norm < "$WORK/http_ctx.json")" ]; then
  pass ws.8 'HTTP context 与 WS neighborhood 归一化逐字段相等（同一 BFS 单源）'
else
  fail ws.8 "ws=$(norm < "$WORK/ws_nbhd.json") http=$(norm < "$WORK/http_ctx.json")"
fi

# ---------- 服务器臂 2：--auth（upgrade 401 / Basic 放行） ----------

rena_stop
rena_start --auth 'demo:secret'
set +e
( cd "$WORK" && python ws_auth.py "$PORT" ) > "$WORK/py2.out" 2>&1
pyrc2=$?
set -e
cat "$WORK/py2.out"
collect "$WORK/py2.out"
[ $pyrc2 -eq 0 ] || fail ws.py2 "ws_auth.py 退出码 $pyrc2"

# ---------- 收尾 ----------

rena_stop
echo
TOTAL=$((PASS_N + FAIL_N))
echo "SMOKE $SLUG $([ $FAIL_N -eq 0 ] && echo PASS || echo FAIL) ($PASS_N/$TOTAL)"
[ $FAIL_N -eq 0 ]
