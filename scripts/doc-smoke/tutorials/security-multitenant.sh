#!/usr/bin/env bash
# doc-smoke: security-multitenant.md —— 教程可执行性实测（批 CD 分片）。
# 断言来源：docs/user-guide/howto/security-multitenant.md「逐步实操」与「验证」段逐条「→」。
# 四阶段：A 明文 --auth → B TLS+ACL+多库配额（disk）→ C 启动期互锁探针 → D 限流。
# 端口 3147（阶段复用，逐阶段停起）+ 3148（run-to-exit 探针，不监听）；
# 本组专属段 3141~3149，绝不占用 3030/3031/3045。
#
# argon2 降级注记：本机无 argon2-cffi（python -c "import argon2" 失败实测），
# 按教程「验证」段纪律退化为 --auth USER:PASS 明文二段形态完成核心断言；
# ACL/TLS 均用真文件（acl.txt / openssl 自签证书对）。机器装了 argon2-cffi 时
# 自动走 --auth-file 三段租户形态（同一套断言）。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
[ -x "$BIN" ] || { echo "FAIL: $BIN 不存在（先 cargo build --release -p rena）"; exit 1; }
SLUG="security-multitenant"
PORT=3147
PROBE_PORT=3148
WORK="$ROOT/target/doc-smoke/$SLUG"
LOG="$WORK/rena.log"
OWNER="$WORK/rena.owner"
RUN_ID="docsmoke-$SLUG-$$"
PASS=0; TOTAL=0
SCHEME="http"; KCURL=()   # 阶段 B 切 https + curl -k

rm -rf "$WORK"; mkdir -p "$WORK"

log()   { echo "[$SLUG] $*"; }
check() { # id desc expected actual
  TOTAL=$((TOTAL+1))
  if [ "$3" = "$4" ]; then PASS=$((PASS+1)); echo "  [$1] PASS  $2"
  else echo "  [$1] FAIL  $2（expected [$3] got [$4]）"; fi
}

req() {
  local b="$WORK/.body" h="$WORK/.headers"
  RCODE="$(curl -s "${KCURL[@]}" -o "$b" -D "$h" -w '%{http_code}' "$@" || true)"
  RBODY="$(cat "$b" 2>/dev/null || true)"
  RHEAD="$(cat "$h" 2>/dev/null || true)"
}

jpy() {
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
    req -o /dev/null "$SCHEME://127.0.0.1:$PORT/\$/ping" 2>/dev/null && return 0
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

port_free() { netstat -ano | awk -v p=":$1" '$2 ~ p"$" && /LISTENING/' | grep -q . && return 1 || return 0; }

# run-to-exit：启动期 fail-fast 探针（不监听端口 = 必须已退出）
run_to_exit() { # $@ = serve 之后的参数 → EXIT_STATUS + $WORK/exit.log
  local p i st=0
  "$BIN" serve --port "$PROBE_PORT" "$@" >"$WORK/exit.log" 2>&1 </dev/null &
  p=$!
  for ((i=0; i<60; i++)); do kill -0 "$p" 2>/dev/null || break; sleep 0.1; done
  if kill -0 "$p" 2>/dev/null; then
    kill -9 "$p" 2>/dev/null || true; wait "$p" 2>/dev/null || true
    EXIT_STATUS="RUNNING"; return 0
  fi
  wait "$p" 2>/dev/null || st=$?
  EXIT_STATUS="$st"
}

cleanup() {
  rena_stop || true
  local allfree=yes p
  for p in "$PORT" "$PROBE_PORT"; do port_free "$p" || allfree=no; done
  log "cleanup：端口 $PORT/$PROBE_PORT 空=$allfree"
}
trap cleanup EXIT

ASK_QUERY='ASK { <urn:none> <urn:p> 1 }'   # 空库上恒 false（注意 ASK{} 按 SPARQL 语义恒 true）
ask_ds() { # $1=dataset；其余 curl 参数（如 -u）透传
  local ds="$1"; shift
  req -G "$@" "$SCHEME://127.0.0.1:$PORT/dataset/$ds/query" --data-urlencode "query=$ASK_QUERY"
}
ask_none() { ask_ds default "$@"; }

# ============ 阶段 A：开发态 --auth 明文（教程步骤 1） ============
log "阶段 A：--auth ops:dev-only-pass（http，端口 $PORT）"
rena_start --auth 'ops:dev-only-pass'

req "$SCHEME://127.0.0.1:$PORT/\$/health"
check SEC-01 "/$/health 无凭证 → 200 + status=ok" "200|ok" "$RCODE|$(jpy 'print(d["status"])')"
probe=all_ok
for u in '/$/health' '/$/ping' '/dataset/$/ping'; do
  req "$SCHEME://127.0.0.1:$PORT$u"
  [ "$RCODE" = 200 ] || probe="BAD:$u=$RCODE"
done
check SEC-02 "探活三端点无凭证全 200（豁免面）" "all_ok" "$probe"

ask_none
www=no; printf '%s' "$RHEAD" | grep -qi 'WWW-Authenticate: Basic realm="rena"' && www=yes
check SEC-03 "query 无凭证 → 401 + WWW-Authenticate: Basic realm=\"rena\"" "401+yes" "$RCODE+$www"

ask_none -u ops:dev-only-pass
check SEC-04 "query 带凭证 → 200 + boolean=false" "200|false" "$RCODE|$(jpy 'print(str(d["boolean"]).lower())')"
rena_stop

# ============ 阶段 B：TLS + 多用户 + ACL + 多库配额（教程步骤 2~5） ============
log "阶段 B：TLS + auth + ACL + --max-datasets 3（disk，https，端口 $PORT）"
# openssl 是原生 Windows 二进制：-subj 须禁 MSYS 路径转换（否则 /CN= 变盘符路径），
# 但禁用后文件参数也不自动转换了——用 cygpath -w 显式给 Windows 路径
CERT_W="$(cygpath -w "$WORK/cert.pem")"; KEY_W="$(cygpath -w "$WORK/key.pem")"
MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*' \
  openssl req -x509 -newkey rsa:2048 -nodes -keyout "$KEY_W" -out "$CERT_W" \
  -days 2 -subj '/CN=127.0.0.1' >/dev/null 2>&1
[ -s "$WORK/cert.pem" ] && [ -s "$WORK/key.pem" ] || { echo "FAIL: 自签证书生成失败"; exit 1; }

AUTH_ARGS=()
if python -c 'import argon2' 2>/dev/null; then
  # argon2-cffi 在机：--auth-file 三段租户形态（教程步骤 2 主路径）
  python - >"$WORK/auth.txt" <<'PY'
from argon2 import PasswordHasher
ph = PasswordHasher(time_cost=2, memory_cost=19456, parallelism=1)
for line in ["ops " + ph.hash("ops-strong-pass"),
             "acme alice " + ph.hash("alice-pass"),
             "acme bob " + ph.hash("bob-pass")]:
    parts = line.split(" ", 2) if line.startswith("acme") else line.split(" ", 1)
    print(":".join(parts))
PY
  cat >"$WORK/acl.txt" <<'EOF'
ops=*,rwa
acme:alice=project-a,rw
acme:bob=public,r
EOF
  AUTH_ARGS=(--auth-file "$WORK/auth.txt" --acl-file "$WORK/acl.txt")
  log "argon2 可用：--auth-file 三段租户形态"
else
  # 降级：--auth 明文二段（教程步骤 1 形态）——ACL/TLS 仍用真文件；断言集不变
  cat >"$WORK/acl.txt" <<'EOF'
ops=*,rwa
alice=project-a,rw
bob=public,r
EOF
  AUTH_ARGS=(--auth 'ops:ops-strong-pass' --auth 'alice:alice-pass' --auth 'bob:bob-pass'
    --acl-file "$WORK/acl.txt")
  log "argon2-cffi 不在机 → 降级 --auth 明文二段（ACL/TLS 真文件，断言不减）"
fi

SCHEME="https"; KCURL=(-k)
mkdir -p "$WORK/data"
rena_start --storage disk --dir "$WORK/data" --tls-cert "$WORK/cert.pem" --tls-key "$WORK/key.pem" \
  --max-datasets 3 "${AUTH_ARGS[@]}"

req "$SCHEME://127.0.0.1:$PORT/\$/ping"
check SEC-05 "HTTPS 直听（-k 自签）→ /$/ping 200" 200 "$RCODE"
SCHEME_SAVE="$SCHEME"
req "http://127.0.0.1:$PORT/\$/ping"
check SEC-06 "同一端口明文 http → 拒绝（curl 连接失败 000）" 000 "$RCODE"

req -u ops:ops-strong-pass "$SCHEME://127.0.0.1:$PORT/\$/datasets"
check SEC-07 "ops（*,rwa）GET /$/datasets → 200（Admin 档）" 200 "$RCODE"
req -u alice:alice-pass "$SCHEME://127.0.0.1:$PORT/\$/datasets"
check SEC-08 "alice（rw 档）GET /$/datasets → 403" 403 "$RCODE"

req -u ops:ops-strong-pass -X POST "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=project-a&dbType=rena-disk"
check SEC-09 "POST 建库 project-a（rena-disk）→ 200 + {name,dbType}" "OK" "$(jpy '
ok = d.get("name") == "project-a" and d.get("dbType") == "rena-disk"
print("OK" if ok else "BAD:" + json.dumps(d))')"
req -u ops:ops-strong-pass -X POST "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=project-a&dbType=rena-disk"
check SEC-10 "重复建库 → 409" 409 "$RCODE"
req -u ops:ops-strong-pass -X POST "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=-bad&dbType=rena-disk"
check SEC-11 "非法名 -bad → 400" 400 "$RCODE"
req -u ops:ops-strong-pass -X POST "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=x1&dbType=tdb2"
check SEC-12 "dbType=tdb2（旧值）→ 400" 400 "$RCODE"
req -u ops:ops-strong-pass -X POST "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=x2&dbType=rena-mem"
check SEC-13 "dbType=rena-mem 与 disk 进程引擎不匹配 → 400" 400 "$RCODE"
req -u ops:ops-strong-pass -X POST "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=public&dbType=rena-disk"
check SEC-14 "建库 public → 200（配额内第 3 库）" 200 "$RCODE"
req -u ops:ops-strong-pass -X POST "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=extra&dbType=rena-disk"
check SEC-15 "超 --max-datasets 3 建第 4 库 → 429" 429 "$RCODE"

req -u alice:alice-pass -X POST "$SCHEME://127.0.0.1:$PORT/dataset/project-a/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA { <urn:t:1> <urn:p> "v" }'
check SEC-16 "alice 写 project-a（rw）→ 204" 204 "$RCODE"
req -u bob:bob-pass -X POST "$SCHEME://127.0.0.1:$PORT/dataset/project-a/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA { <urn:t:2> <urn:p> "v" }'
check SEC-17 "bob 写 project-a（无规则匹配）→ 403" 403 "$RCODE"
ask_ds project-a -u bob:bob-pass
check SEC-18 "bob 读 project-a（无规则匹配）→ 403" 403 "$RCODE"

req -u ops:ops-strong-pass -X DELETE "$SCHEME://127.0.0.1:$PORT/\$/datasets?dbName=project-a"
check SEC-19 "ops 删库 project-a → 200 + {deleted}" "OK" "$(jpy '
print("OK" if d.get("deleted") == "project-a" else "BAD:" + json.dumps(d))')"

# —— 旁路记录（不计 n/n）：批 CE 起 EC intervals 归 Read，合法身份可读 ——
req -u ops:ops-strong-pass "$SCHEME://127.0.0.1:$PORT/dataset/default/ec/intervals"
ec_code="$RCODE"
ask_none -u ops:ops-strong-pass
if [ "$ec_code" = "200" ] && [ "$RCODE" = "200" ]; then
  echo "  [BONUS] PASS  ec/intervals 与 query 均为 200（合法身份具备 Read 权限）"
else
  echo "  [BONUS] NOTE  ec/intervals=$ec_code / query=$RCODE（合法 Read 身份预期均为 200）"
fi
rena_stop
SCHEME="http"; KCURL=()

# ============ 阶段 C：启动期互锁（run-to-exit，端口 3148 不监听） ============
run_to_exit --acl-file "$WORK/acl.txt"
nz=no; [ "$EXIT_STATUS" != "0" ] && [ "$EXIT_STATUS" != "RUNNING" ] && nz=yes
grep -qi 'acl-file' "$WORK/exit.log" && hit=yes || hit=no
check SEC-20 "--acl-file 无认证面启动 → 非零退出 + acl-file 指认" "yes+yes" "$nz+$hit"

run_to_exit --tls-cert "$WORK/cert.pem"
nz=no; [ "$EXIT_STATUS" != "0" ] && [ "$EXIT_STATUS" != "RUNNING" ] && nz=yes
grep -qi 'tls' "$WORK/exit.log" && hit=yes || hit=no
check SEC-21 "只给 --tls-cert 不给 --tls-key → 非零退出 + tls 指认" "yes+yes" "$nz+$hit"

# ============ 阶段 D：限流（教程验证表 429+Retry-After；参数缩小加速，行为同型） ============
log "阶段 D：--rate-limit 5（http，端口 $PORT）"
rena_start --auth 'ratelimit:rl-pass' --rate-limit 5
codes=""
for i in 1 2 3 4 5 6; do
  req -u ratelimit:rl-pass -G "$SCHEME://127.0.0.1:$PORT/dataset/default/query" --data-urlencode "query=$ASK_QUERY"
  codes="$codes $RCODE"
done
retry=no; printf '%s' "$RHEAD" | grep -qi '^Retry-After:' && retry=yes
check SEC-22 "同 key 第 6 次请求 → 429 + Retry-After" "200 200 200 200 200 429+yes" "$(echo "$codes" | sed 's/^ //')+$retry"
rena_stop

if [ "$PASS" -eq "$TOTAL" ]; then echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"; exit 0
else echo "SMOKE $SLUG FAIL ($PASS/$TOTAL)"; exit 1; fi
