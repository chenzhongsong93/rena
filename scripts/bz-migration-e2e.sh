#!/usr/bin/env bash
# bz-migration-e2e.sh — 批 BZ：多版本并发升级 e2e harness（P3 验收 6）。
#
# 用法：bz-migration-e2e.sh up|down|status|e2e
#   up     构建 debug 二进制 + 起 rena（disk，3083）
#   down   停 rena + 清数据目录/日志（军规：探针用后删）
#   status rena 存活态 + 默认图计数
#   e2e    W1~W4 验收矩阵全跑（spec 预注册）：
#     W1 零停机并发读（迁移全程并发 COUNT 恒 200 + 谓词改名原子翻转——
#        读者只见旧态或新态，不见中间态）
#     W2 失败注入回滚（SHACL 门 422——数据零残留 + current 未翻 +
#        审计图零 MigrationRecord）
#     W3 会话重启 resume drift（disk——开会话 → kill 重启 → 外部写 →
#        resume 报 drift current>recorded）
#     W4 单机零退化（memory 实例：query/update/GSP roundtrip 逐字不动 +
#        version 端点 memory 400 诚实降级 + 未知库 404）
#
# 断言输出：每步 [Wx.y] PASS/FAIL + 末尾 "E2E RESULT: PASS/FAIL (n/m)"。
#
# 环境注意：NO_PROXY 前置（http() 单源）；3030/3045 禁碰——本脚本 3083/3084。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUN_ID_RAW="${RENA_E2E_RUN_ID:-bz-standalone}"
RUN_ID="$(printf '%s' "$RUN_ID_RAW" | tr -cs 'A-Za-z0-9_.-' '-')"
RUN_ID="${RUN_ID#-}"; RUN_ID="${RUN_ID%-}"
RUN_DIR="${RENA_E2E_RUN_DIR:-$ROOT/target/bz-e2e-run}"
PORT="${RENA_BZ_PORT:-3083}"
PORT_MEM="${RENA_BZ_PORT_MEM:-3084}"
DS=bz-e2e
DATA="$RUN_DIR/bz-e2e-data"
BIN="${RENA_BIN:-$ROOT/target/debug/rena}"
RENA_SKIP_BUILD="${RENA_SKIP_BUILD:-0}"
LOG="$RUN_DIR/bz-e2e-rena.log"
RENA_PID=""
READER_OWNER="$RUN_DIR/bz-reader.owner"
BZ_E2E_ACTIVE=0
ONT1="http://ex/ontology/1"
ONT2="http://ex/ontology/2"
SHAPES_G="http://ex/shapes"

PASS_N=0
FAIL_N=0

log() { echo "[bz-e2e] $*"; }
pass() { PASS_N=$((PASS_N+1)); echo "  [$1] PASS  $2"; }
fail() { FAIL_N=$((FAIL_N+1)); echo "  [$1] FAIL  $2"; }

http() { NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost curl -s "$@"; }

native_pid() { # Git Bash/MSYS pid -> Win32 pid；POSIX 原样
  local shell_pid=$1 pid ppid pgid winpid rest
  if command -v powershell.exe >/dev/null 2>&1; then
    while read -r pid ppid pgid winpid rest; do
      if [ "$pid" = "$shell_pid" ] && [[ "$winpid" =~ ^[0-9]+$ ]]; then printf '%s\n' "$winpid"; return 0; fi
    done < <(ps -W -l -p "$shell_pid" 2>/dev/null)
    return 1
  fi
  printf '%s\n' "$shell_pid"
}

process_snapshot() { # native pid -> startedMarker<TAB>commandLine
  local pid=$1 ps stat rest marker command output
  if command -v powershell.exe >/dev/null 2>&1; then
    ps="\$p=Get-CimInstance Win32_Process -Filter \"ProcessId = $pid\"; if (\$null -ne \$p) { \$m=\$p.CreationDate.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ss.fffffffZ'); \$c=[string]\$p.CommandLine; \$c=\$c -replace '[\\r\\n\\t]',' '; Write-Output (\$m + [char]9 + \$c) }"
    output="$(powershell.exe -NoProfile -NonInteractive -Command "$ps" 2>/dev/null | tr -d '\r')"
    [ -n "$output" ] || return 1
    printf '%s\n' "$output"
    return 0
  fi
  [ -r "/proc/$pid/stat" ] && [ -r "/proc/$pid/cmdline" ] || return 1
  stat="$(<"/proc/$pid/stat")"; rest="${stat##*) }"; read -r -a fields <<< "$rest"
  marker="${fields[19]:-}"; [ -n "$marker" ] || return 1
  command="$(tr '\0' ' ' < "/proc/$pid/cmdline")"
  printf 'proc:%s\t%s\n' "$marker" "$command"
}

owner_path_for_port() { printf '%s/bz-rena-%s.owner\n' "$RUN_DIR" "$1"; }

write_owner() { # shell pid type path；record 中 pid 始终为原生 PID
  local shell_pid=$1 type=$2 path=$3 pid="" snapshot="" marker temporary="$3.tmp.$$" i
  for ((i=0; i<40; i++)); do
    pid="$(native_pid "$shell_pid" 2>/dev/null || true)"
    [ -n "$pid" ] && snapshot="$(process_snapshot "$pid" 2>/dev/null || true)"
    [ -n "$snapshot" ] && break; sleep 0.05
  done
  [ -n "$snapshot" ] || { log "owner record FAIL：无法读取 shellPid=$shell_pid type=$type"; return 1; }
  marker="${snapshot%%$'\t'*}"
  mkdir -p "$RUN_DIR"
  printf 'schemaVersion=1\nrunId=%s\npid=%s\nstartedMarker=%s\ntype=%s\nshellPid=%s\n' \
    "$RUN_ID" "$pid" "$marker" "$type" "$shell_pid" > "$temporary"
  mv -f "$temporary" "$path"
}

terminate_owner() { # path expected-type
  local path=$1 expected=$2 key value owner_run="" owner_pid="" owner_started="" owner_type=""
  local snapshot marker command i
  [ -f "$path" ] || return 0
  while IFS='=' read -r key value; do
    case "$key" in runId) owner_run=$value;; pid) owner_pid=$value;; startedMarker) owner_started=$value;; type) owner_type=$value;; esac
  done < "$path"
  if [ "$owner_run" != "$RUN_ID" ] || ! [[ "$owner_pid" =~ ^[0-9]+$ ]] \
     || [ -z "$owner_started" ] || [ "$owner_type" != "$expected" ]; then
    log "cleanup FAIL：owner record 不完整/非本轮/类型不符，禁止终止（$path）"; return 1
  fi
  snapshot="$(process_snapshot "$owner_pid" 2>/dev/null || true)"
  if [ -z "$snapshot" ]; then rm -f "$path"; return 0; fi
  marker="${snapshot%%$'\t'*}"; command="${snapshot#*$'\t'}"
  if [ "$marker" != "$owner_started" ]; then
    log "cleanup FAIL：PID $owner_pid 创建标记不匹配，禁止误杀"; return 1
  fi
  case "$expected" in
    rena) local cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
      [[ "${command,,}" =~ $cmd_re ]] \
      || { log "cleanup FAIL：PID $owner_pid 非 rena，禁止误杀（$command）"; return 1; } ;;
    bz-reader) [[ "${command,,}" == *"bz-migration-e2e.sh"* ]] \
      || { log "cleanup FAIL：PID $owner_pid 非本 harness reader，禁止误杀（$command）"; return 1; } ;;
  esac
  if command -v powershell.exe >/dev/null 2>&1; then
    taskkill //T //PID "$owner_pid" >/dev/null 2>&1 || true
  else
    kill -TERM "$owner_pid" 2>/dev/null || true
  fi
  for ((i=0; i<50; i++)); do process_still_owned "$owner_pid" "$owner_started" "$expected" || break; sleep 0.2; done
  if process_still_owned "$owner_pid" "$owner_started" "$expected"; then
    taskkill //T //F //PID "$owner_pid" >/dev/null 2>&1 || kill -KILL "$owner_pid" 2>/dev/null || true
  fi
  for ((i=0; i<50; i++)); do process_still_owned "$owner_pid" "$owner_started" "$expected" || break; sleep 0.1; done
  if process_still_owned "$owner_pid" "$owner_started" "$expected"; then log "cleanup FAIL：owned PID $owner_pid 仍存活"; return 1; fi
  rm -f "$path"
}

process_still_owned() { # native pid marker type
  local snapshot marker command
  snapshot="$(process_snapshot "$1" 2>/dev/null || true)"; [ -n "$snapshot" ] || return 1
  marker="${snapshot%%$'\t'*}"; command="${snapshot#*$'\t'}"
  [ "$marker" = "$2" ] || return 1
  case "$3" in
    rena) local cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
      [[ "${command,,}" =~ $cmd_re ]] ;;
    bz-reader) [[ "${command,,}" == *"bz-migration-e2e.sh"* ]] ;;
    *) return 1 ;;
  esac
}

stop_reader() { terminate_owner "$READER_OWNER" bz-reader; }

bz_exit_cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  if [ $BZ_E2E_ACTIVE -eq 1 ]; then cmd_down || rc=1; fi
  exit "$rc"
}
trap bz_exit_cleanup EXIT
trap 'exit 130' INT TERM

q_count() { # $1=端口（缺省 3083）
  http -X POST "http://127.0.0.1:${1:-$PORT}/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" \
    -H "Accept: application/sparql-results+json" \
    -d "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }" | \
    sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1
}

q_migration_snapshot() { # 输出：http_code old_count new_count
  local body_file code old new
  body_file="$(mktemp)"
  code=$(http -o "$body_file" -w "%{http_code}" -X POST \
    "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" \
    -H "Accept: application/sparql-results+json" \
    --data-binary 'SELECT ?old ?new WHERE {
      { SELECT (COUNT(*) AS ?old) WHERE { ?s <urn:m:old> ?o } }
      { SELECT (COUNT(*) AS ?new) WHERE { ?s <urn:m:new> ?o } }
    }' 2>/dev/null) || code="ERR"
  old=$(jq -r '.results.bindings[0].old.value // empty' "$body_file" 2>/dev/null || true)
  new=$(jq -r '.results.bindings[0].new.value // empty' "$body_file" 2>/dev/null || true)
  rm -f "$body_file"
  printf '%s %s %s\n' "$code" "$old" "$new"
}

q_rows() { # $1=SPARQL $2=端口（缺省 3083）——SELECT 行数（bindings 数组长度近似）
  http -X POST "http://127.0.0.1:${2:-$PORT}/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" \
    -H "Accept: application/sparql-results+json" \
    -d "$1" | grep -o '"bindings"' | wc -l
}

rena_start() { # $1=端口 $2=storage $3=dir（memory 可空）
  local port=$1 storage=$2 dir=${3:-}
  local args=(serve --storage "$storage" --port "$port" --dataset-name $DS)
  [ -n "$dir" ] && args+=(--dir "$dir")
  # 完全脱离调用方管道（nohup + </dev/null——后台驻留进程继承管道写端
  # 会让调用方的 tail/捕获永不 EOF 悬挂，批 BY e2e 实测坑留档）
  mkdir -p "$RUN_DIR"
  (
    cd "$ROOT" || exit 1
    NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
      nohup "$BIN" "${args[@]}" >"$LOG" 2>&1 </dev/null &
    printf '%s\n' $! > "$RUN_DIR/bz-rena-$port.pid.tmp"
  ) >/dev/null 2>&1 </dev/null
  local pid="$(<"$RUN_DIR/bz-rena-$port.pid.tmp")" t=0
  rm -f "$RUN_DIR/bz-rena-$port.pid.tmp"
  write_owner "$pid" rena "$(owner_path_for_port "$port")" \
    || { kill "$pid" 2>/dev/null || true; return 1; }
  while [ $t -lt 30 ]; do
    if http -o /dev/null "http://127.0.0.1:$port/\$/ping" 2>/dev/null; then return 0; fi
    sleep 1; t=$((t+1))
  done
  log "rena 启动超时（port $port）"; tail -30 "$LOG" || true; return 1
}

rena_stop() { # $1=端口；owner record 是唯一终止凭据，绝不按端口盲杀
  terminate_owner "$(owner_path_for_port "$1")" rena
}

gsp_default() { # $1=NT 载荷
  http -X POST "http://127.0.0.1:$PORT/dataset/$DS/data?default" \
    -H "Content-Type: application/n-triples" -d "$1" -o /dev/null -w "%{http_code}"
}

gsp_named() { # $1=图 IRI $2=Turtle 载荷
  http -X POST "http://127.0.0.1:$PORT/dataset/$DS/data?graph=$1" \
    -H "Content-Type: text/turtle" -d "$2" -o /dev/null -w "%{http_code}"
}

ont_register() { # $1=图 $2=versionInfo $3=makeCurrent
  http -X POST "http://127.0.0.1:$PORT/dataset/$DS/ontology/versions?graph=$1&versionInfo=$2&makeCurrent=$3" \
    -H "Content-Type: text/turtle" \
    -d "<$1> a <http://www.w3.org/2002/07/owl#Ontology> ." -o /dev/null -w "%{http_code}"
}

migrate() { # $1=JSON body → stdout "code|body"
  http -X POST "http://127.0.0.1:$PORT/dataset/$DS/migration" \
    -H "Content-Type: application/json" -d "$1" -w "\n%{http_code}"
}

cmd_up() {
  BZ_E2E_ACTIVE=1
  cmd_down >/dev/null || exit 1
  if [ "$RENA_SKIP_BUILD" = "1" ]; then
    [ -x "$BIN" ] || { log "错误：RENA_SKIP_BUILD=1 但 RENA_BIN 不可执行：$BIN"; exit 1; }
    log "复用外置二进制（RENA_BIN=$BIN）"
  else
    log "构建 debug 二进制"
    ( cd "$ROOT" && cargo build -p rena )
  fi
  rm -rf "$DATA"
  rena_start $PORT disk "$DATA"
  log "up 完成：rena=http://127.0.0.1:$PORT/dataset/$DS（disk $DATA）"
  BZ_E2E_ACTIVE=0
}

cmd_down() {
  local failed=0
  stop_reader || failed=1
  rena_stop "$PORT" || failed=1
  rena_stop "$PORT_MEM" || failed=1
  if [ $failed -eq 0 ]; then
    rm -rf "$DATA" "$LOG"
    log "down 完成（仅清理本轮 owner 资源）"
  else
    log "down FAIL（所有权不匹配或终止失败；数据/日志证据保持不动）"
  fi
  return $failed
}

cmd_status() {
  if http -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null; then
    echo "rena: up (port $PORT) 默认图 COUNT=$(q_count)"
  else
    echo "rena: down"
  fi
}

cmd_e2e() {
  BZ_E2E_ACTIVE=1
  if ! http -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null; then
    log "rena 未起——先执行 up"; exit 1
  fi

  # ---- 播种：200 条旧谓语三元组 + 本体两版本在册 ----
  log "播种 200 条 + 本体注册"
  local seed="" i
  for i in $(seq 0 199); do seed="$seed<urn:m:s$i> <urn:m:old> \"v$i\" .\n"; done
  printf '%b' "$seed" > "$RUN_DIR/bz-e2e-seed.nt"
  local code; code=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/data?default" \
    -H "Content-Type: application/n-triples" --data-binary "@$RUN_DIR/bz-e2e-seed.nt" \
    -o /dev/null -w "%{http_code}")
  rm -f "$RUN_DIR/bz-e2e-seed.nt"
  [ "$code" = "200" ] && pass W0.1 "播种 200 条（GSP 200）" || { fail W0.1 "播种非 200（$code）"; }
  code=$(ont_register $ONT1 1.0 true)
  [ "$code" = "200" ] || [ "$code" = "201" ] || fail W0.2 "ont1 注册非 200/201（$code）"
  code=$(ont_register $ONT2 2.0 false)
  [ "$code" = "200" ] || [ "$code" = "201" ] || fail W0.3 "ont2 注册非 200/201（$code）"

  # ---- W1 零停机并发读 ----
  log "W1 迁移 + 并发读"
  local rlog="$RUN_DIR/bz-e2e-reader.log"; : > "$rlog"
  ( while :; do q_migration_snapshot >> "$rlog"; done ) </dev/null >/dev/null 2>&1 & local reader=$!
  write_owner "$reader" bz-reader "$READER_OWNER" \
    || { kill "$reader" 2>/dev/null || true; fail W1.0 "reader owner record 建立失败"; }
  # 先观察到完整旧态再开始迁移，确保 reader 确实跨越提交窗口。
  local t=0
  while [ $t -lt 50 ] && ! grep -q '^200 200 0$' "$rlog"; do sleep 0.02; t=$((t+1)); done
  local resp; resp=$(migrate '{"script":"DELETE { ?s <urn:m:old> ?o } INSERT { ?s <urn:m:new> ?o } WHERE { ?s <urn:m:old> ?o }","makeCurrent":"http://ex/ontology/2","note":"rename-predicate"}')
  # 迁移返回后仍让同一 reader 观察到完整新态；全部样本只能是 old/new 两终态。
  t=0
  while [ $t -lt 50 ] && ! grep -q '^200 0 200$' "$rlog"; do sleep 0.02; t=$((t+1)); done
  stop_reader || fail W1.0 "reader cleanup 所有权校验/终止失败"
  wait "$reader" 2>/dev/null || true
  local mcode; mcode=$(echo "$resp" | tail -1)
  local mbody; mbody=$(echo "$resp" | sed '$d')
  [ "$mcode" = "200" ] && echo "$mbody" | grep -q '"migrated":true' \
    && pass W1.1 "迁移 200 migrated=true" || fail W1.1 "迁移异常（$mcode）：$mbody"
  echo "$mbody" | grep -q "\"current\":\"$ONT2\"" \
    && pass W1.2 "current 原子翻转 ont2" || fail W1.2 "current 未翻：$mbody"
  local bad; bad=$(grep -Evc '^200 (200 0|0 200)$' "$rlog" || true)
  local nreads; nreads=$(wc -l < "$rlog")
  local saw_old=0 saw_new=0
  grep -q '^200 200 0$' "$rlog" && saw_old=1
  grep -q '^200 0 200$' "$rlog" && saw_new=1
  [ "$bad" = "0" ] && [ "$nreads" -ge 2 ] && [ $saw_old -eq 1 ] && [ $saw_new -eq 1 ] \
    && pass W1.3 "并发 reader 跨提交窗 $nreads 次，只见完整旧态(200/0)或新态(0/200)" \
    || fail W1.3 "并发读非原子（reads=$nreads bad=$bad old=$saw_old new=$saw_new；$(tr '\n' ';' < "$rlog")）"
  local oldn; oldn=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" -H "Accept: application/sparql-results+json" \
    -d "SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:m:old> ?o }" | sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1)
  local newn; newn=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" -H "Accept: application/sparql-results+json" \
    -d "SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:m:new> ?o }" | sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1)
  [ "$oldn" = "0" ] && [ "$newn" = "200" ] \
    && pass W1.4 "编辑生效（old=0/new=200——读者无中间态暴露）" \
    || fail W1.4 "编辑计数异（old=$oldn new=$newn）"
  rm -f "$rlog"

  # ---- W2 失败注入回滚（SHACL 门）----
  log "W2 SHACL 门 422 回滚"
  # PREFIX 关键字形式（@prefix 行首 @ 会被 curl -d 当文件引用——批 BR 教训）
  local shapes='PREFIX sh: <http://www.w3.org/ns/shacl#>
PREFIX ex: <http://ex/>
ex:ThingShape a sh:NodeShape ; sh:targetClass ex:Thing ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ] .'
  code=$(gsp_named "$SHAPES_G" "$shapes")
  [ "$code" = "200" ] || [ "$code" = "201" ] || { fail W2.0 "shapes 装载失败（$code）"; }
  local audit_before; audit_before=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" -H "Accept: application/sparql-results+json" \
    -d "SELECT (COUNT(*) AS ?c) WHERE { GRAPH <urn:rena:sys:audit> { ?s a <https://rena.dev/ns/MigrationRecord> } }" | sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1)
  resp=$(migrate '{"script":"INSERT DATA { <urn:x> a <http://ex/Thing> }","shapesGraph":"http://ex/shapes","makeCurrent":"http://ex/ontology/1"}')
  mcode=$(echo "$resp" | tail -1); mbody=$(echo "$resp" | sed '$d')
  [ "$mcode" = "422" ] && echo "$mbody" | grep -q '"conforms":false' \
    && pass W2.1 "SHACL 门 422 + conforms=false" || fail W2.1 "预期 422（实得 $mcode）：$mbody"
  local residue; residue=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" -H "Accept: application/sparql-results+json" \
    -d "SELECT (COUNT(*) AS ?c) WHERE { ?s a <http://ex/Thing> }" | sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1)
  [ "$residue" = "0" ] && pass W2.2 "违例写入零残留" || fail W2.2 "违例残留（$residue）"
  local cur; cur=$(http "http://127.0.0.1:$PORT/dataset/$DS/ontology/versions" | grep -o '"current":"[^"]*"' | head -1)
  echo "$cur" | grep -q "$ONT2" \
    && pass W2.3 "current 未翻（仍 ont2——失败迁移不触碰 registry）" \
    || fail W2.3 "current 漂移：$cur"
  local audit_after; audit_after=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" -H "Accept: application/sparql-results+json" \
    -d "SELECT (COUNT(*) AS ?c) WHERE { GRAPH <urn:rena:sys:audit> { ?s a <https://rena.dev/ns/MigrationRecord> } }" | sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1)
  [ "$audit_after" = "${audit_before:-0}" ] \
    && pass W2.4 "审计图零新增（失败迁移不留 MigrationRecord）" \
    || fail W2.4 "审计漂移（before=${audit_before:-?} after=$audit_after）"

  # ---- W3 会话重启 resume（批 CA 持久坐标口径）----
  # 批 CA（ADR-CA1）起 committed_version = 持久 txid：跨进程持久（superblock
  # last_ckpt + WAL 回放恢复 + 孤儿 Commit 修复——允许 gap 绝不 reuse 绝不
  # 回退）。【批 CA 翻转注记】本段旧口径「默认图视图进程内计数/命名图写
  # 不推进/replay 恒 1/重启复位」已被批 CA 探针实证推翻（命名图写 0→1
  # 推进、坐标跨重启保持）——下文断言已按持久 txid 口径重写。
  log "W3 会话 resume（kill 重启，批 CA 持久坐标口径）"
  local v0; v0=$(http "http://127.0.0.1:$PORT/dataset/$DS/version" | \
    sed -n 's/.*"committedVersion":\([0-9]*\).*/\1/p')
  local sj; sj=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/agent/sessions" \
    -H "Content-Type: application/json" -d '{"agentId":"bz-e2e-agent"}')
  local sid; sid=$(echo "$sj" | sed -n 's/.*"sessionId":"\([^"]*\)".*/\1/p')
  [ -n "$sid" ] && pass W3.1 "会话开启（sessionId=$sid）" || { fail W3.1 "会话开启失败：$sj"; }
  local v_before; v_before=$(http "http://127.0.0.1:$PORT/dataset/$DS/version" | \
    sed -n 's/.*"committedVersion":\([0-9]*\).*/\1/p')
  rena_stop $PORT
  rena_start $PORT disk "$DATA"
  # 批 CA（ADR-CA1）持久 txid 口径：WAL 回放恢复坐标——重启后**不回退**
  #（v_restart ≥ v_before；孤儿 Commit 修复方向 = gap 向上非 reuse）
  local v_restart; v_restart=$(http "http://127.0.0.1:$PORT/dataset/$DS/version" | \
    sed -n 's/.*"committedVersion":\([0-9]*\).*/\1/p')
  local w3code; w3code=$(gsp_default '<urn:d:a> <urn:d:p> "drift" .')
  # 每 commit txid +1（命名图写同推进——批 CA 探针实证 0→1 翻转 BZ 误判）：
  # 两次外部写后精确 +2
  local w3code2; w3code2=$(gsp_default '<urn:d:b> <urn:d:p> "drift2" .')
  local v_after; v_after=$(http "http://127.0.0.1:$PORT/dataset/$DS/version" | \
    sed -n 's/.*"committedVersion":\([0-9]*\).*/\1/p')
  [ "$w3code" = "200" ] && [ "$w3code2" = "200" ] \
    && [ -n "$v_restart" ] && [ -n "$v_after" ] && [ -n "$v_before" ] \
    && [ "$v_restart" -ge "$v_before" ] && [ "$v_after" -eq $((v_restart + 2)) ] \
    && pass W3.2 "跨重启坐标不回退（$v_before→$v_restart）+ 双外部写精确 +2（$v_after——持久 txid 口径，ADR-CA1）" \
    || fail W3.2 "写/版本推进异（GSP=$w3code/$w3code2, before=$v_before restart=$v_restart after=$v_after）"
  local rj; rj=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/agent/sessions/$sid/resume" \
    -H "Content-Type: application/json" -d '{}')
  echo "$rj" | grep -q '"resumed":true' \
    && pass W3.3 "跨重启 resume 记录重钉（resumed=true——会话面持久成立）" \
    || fail W3.3 "resume 重钉失败：$rj"
  # drift 语义【批 CA 翻转钉版】：坐标持久化后跨重启 drift **可呈报且精确**——
  # recorded = open 时记录坐标（v0，open 簿记 +1 被吸收窗容纳）、current =
  # resume 时刻实测（v_after）。本时序 current-recorded = 3（簿记 1 + 外部写 2）
  # 超吸收窗 ⇒ drift = Some{recorded:v0, current:v_after}。旧 BZ 口径「进程内
  # 计数重启复位 ⇒ drift 恒 null」随 ADR-CA1 废弃；INT-243/CA e2e C5.3 同构锁定。
  local rj2; rj2=$(http -X POST "http://127.0.0.1:$PORT/dataset/$DS/agent/sessions/$sid/resume" \
    -H "Content-Type: application/json" -d '{}')
  local d_rec d_cur
  d_rec=$(echo "$rj2" | sed -n 's/.*"recorded":\([0-9]*\).*/\1/p')
  d_cur=$(echo "$rj2" | sed -n 's/.*"current":\([0-9]*\).*/\1/p')
  [ -n "$d_rec" ] && [ -n "$d_cur" ] && [ -n "$v0" ] \
    && [ "$d_rec" -eq "$v0" ] && [ "$d_cur" -eq "$v_after" ] \
    && pass W3.4 "跨重启 drift Some 精确（recorded=$d_rec==open 前坐标 current=$d_cur——持久 txid 口径）" \
    || fail W3.4 "跨重启 drift 精确断言失败（recorded=$d_rec want=$v0; current=$d_cur want=$v_after; resp=$rj2）"

  # ---- W4 单机零退化（memory 实例）----
  log "W4 memory 单机零退化"
  rena_start $PORT_MEM memory ""
  local c4; c4=$(http -X POST "http://127.0.0.1:$PORT_MEM/dataset/$DS/data?default" \
    -H "Content-Type: application/n-triples" -d '<urn:w4:a> <urn:w4:p> "x" .' -o /dev/null -w "%{http_code}")
  local n4; n4=$(q_count $PORT_MEM)
  [ "$c4" = "200" ] && [ "$n4" = "1" ] \
    && pass W4.1 "GSP 写 + COUNT 读 roundtrip 逐字不动" || fail W4.1 "roundtrip 异（$c4/$n4）"
  # ADR-BZ1 v2 口径：MemoryDataset 纪元可读面（批 BO）→ version 200
  # 全零钉扎计数；快照钉扎能力面 = pins POST 400 诚实降级（钉扎语义 disk 原生）
  local v4; v4=$(http -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT_MEM/dataset/$DS/version")
  [ "$v4" = "200" ] && pass W4.2 "version 端点 memory 200 纪元降级面" || fail W4.2 "version memory 实得 $v4"
  local p4; p4=$(http -o /dev/null -w "%{http_code}" -X POST "http://127.0.0.1:$PORT_MEM/dataset/$DS/pins")
  [ "$p4" = "400" ] && pass W4.2b "pins POST memory 400 诚实降级（钉扎面 disk 原生）" || fail W4.2b "pins POST memory 实得 $p4"
  local u4; u4=$(http -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT_MEM/dataset/nosuch/version")
  [ "$u4" = "404" ] && pass W4.3 "未知库 404" || fail W4.3 "未知库实得 $u4"
  rena_stop $PORT_MEM

  echo
  log "E2E RESULT: $([ $FAIL_N -eq 0 ] && echo PASS || echo FAIL) ($PASS_N/$((PASS_N+FAIL_N)))"
  if [ $FAIL_N -gt 0 ]; then
    log "---- rena 日志尾 ----"; tail -30 "$LOG" || true
    exit 1
  fi
}

case "${1:-}" in
  up) cmd_up ;; down) cmd_down ;; status) cmd_status ;; e2e) cmd_e2e ;;
  *) echo "用法：$0 up|down|status|e2e"; exit 2 ;;
esac
