#!/usr/bin/env bash
# by-stream-e2e.sh — 批 BY：Kafka 流式摄入 e2e harness（P3 验收 3）。
#
# 用法：by-stream-e2e.sh up|down|status|e2e
#   up     起 Kafka（apache/kafka:4.1.0 KRaft 单节点）+ 建 topic + 构建
#          kafka feature 二进制 + 起 rena（disk + --stream-kafka）
#   down   清理 Kafka 容器 + rena 进程 + 数据目录（军规：探针用后删）
#   status Kafka/rena 存活态 + 默认图计数 + 控制图游标
#   e2e    W1~W4 验收矩阵全跑（spec 预注册）：
#     W1 真实摄入（producer → rena 消费 → COUNT 追平 100 + 游标图 cursor=100）
#     W2 死信注入（毒行入死信图原文可审计 + 好行不阻断——COUNT 续进 110）
#     W3 kill 恢复（杀 rena → 停机窗产 20 条 → 重启续传——COUNT=130 不重不漏）
#     W4 指标面（/$/metrics 流四指标可见：records_total/deadletter_total/
#        batch_commit_ms/offset gauge=130）
#
# 断言输出：每步 [Wx.y] PASS/FAIL + 末尾 "E2E RESULT: PASS/FAIL (n/m)"；
# FAIL 即 dump rena 日志尾 + kafka 容器日志尾。
#
# 环境注意（批 BV/S2 教训留档）：
#   - Windows 系统代理劫持 127.0.0.1——全部 curl 前置 NO_PROXY（http() 单源）
#   - MSYS 路径转换仅 docker 调用局部关闭
#   - rskafka default-features=false 无压缩支持——producer 必须
#     compression.type=none（选型取证钉版约束）
#   - 3030（验收常驻）/3045（默认容器端口）禁碰——本脚本用 3082
set -euo pipefail
docker() { MSYS_NO_PATHCONV=1 command docker "$@"; }

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUN_ID_RAW="${RENA_E2E_RUN_ID:-by-standalone}"
RUN_ID="$(printf '%s' "$RUN_ID_RAW" | tr -cs 'A-Za-z0-9_.-' '-')"
RUN_ID="${RUN_ID#-}"; RUN_ID="${RUN_ID%-}"
RUN_TOKEN="$(printf '%s' "${RUN_ID:0:40}" | tr '[:upper:]' '[:lower:]')"
RUN_DIR="${RENA_E2E_RUN_DIR:-$ROOT/target/by-e2e-run}"
KAFKA_CTR="rena-by-$RUN_TOKEN-kafka"
KAFKA_IMG=apache/kafka:4.1.0
TOPIC="by-stream-$RUN_TOKEN"
KAFKA_PORT="${RENA_BY_KAFKA_PORT:-9092}"
PORT="${RENA_BY_PORT:-3082}"
DS=by-e2e
DATA="$RUN_DIR/by-e2e-data"
BIN="${RENA_BIN:-$ROOT/target/debug/rena}"
RENA_SKIP_BUILD="${RENA_SKIP_BUILD:-0}"
SPEC="orders=127.0.0.1:${KAFKA_PORT}/${TOPIC}?format=ntriples&batch=50"
RENA_PID=""
RENA_OWNER="$RUN_DIR/by-rena.owner"
LOG="$RUN_DIR/by-e2e-rena.log"
BY_E2E_ACTIVE=0

PASS_N=0
FAIL_N=0

log() { echo "[by-e2e] $*"; }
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

write_owner() { # native pid；record 中 pid 始终为原生 PID
  local native_pid=$1 snapshot="" marker temporary="$RENA_OWNER.tmp.$$"
  snapshot="$(process_snapshot "$native_pid" 2>/dev/null || true)"
  [ -n "$snapshot" ] || { log "owner record FAIL：无法读取 nativePid=$native_pid"; return 1; }
  marker="${snapshot%%$'\t'*}"
  mkdir -p "$RUN_DIR"
  printf 'schemaVersion=1\nrunId=%s\npid=%s\nstartedMarker=%s\ntype=rena\nshellPid=%s\n' \
    "$RUN_ID" "$native_pid" "$marker" "$native_pid" > "$temporary"
  mv -f "$temporary" "$RENA_OWNER"
}

rena_stop() {
  local key value owner_run="" owner_pid="" owner_started="" owner_type="" snapshot marker command i
  [ -f "$RENA_OWNER" ] || { RENA_PID=""; return 0; }
  while IFS='=' read -r key value; do
    case "$key" in runId) owner_run=$value;; pid) owner_pid=$value;; startedMarker) owner_started=$value;; type) owner_type=$value;; esac
  done < "$RENA_OWNER"
  if [ "$owner_run" != "$RUN_ID" ] || ! [[ "$owner_pid" =~ ^[0-9]+$ ]] \
     || [ -z "$owner_started" ] || [ "$owner_type" != rena ]; then
    log "cleanup FAIL：owner record 不完整或非本轮，禁止终止（$RENA_OWNER）"; return 1
  fi
  snapshot="$(process_snapshot "$owner_pid" 2>/dev/null || true)"
  if [ -z "$snapshot" ]; then rm -f "$RENA_OWNER"; RENA_PID=""; return 0; fi
  marker="${snapshot%%$'\t'*}"; command="${snapshot#*$'\t'}"
  local cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  if [ "$marker" != "$owner_started" ] || ! [[ "${command,,}" =~ $cmd_re ]]; then
    log "cleanup FAIL：PID $owner_pid 创建标记/rena 命令不匹配，禁止误杀（command=$command）"; return 1
  fi
  if command -v powershell.exe >/dev/null 2>&1; then
    taskkill //T //PID "$owner_pid" >/dev/null 2>&1 || true
  else
    kill -TERM "$owner_pid" 2>/dev/null || true
  fi
  for ((i=0; i<50; i++)); do process_still_owned "$owner_pid" "$owner_started" rena || break; sleep 0.2; done
  if process_still_owned "$owner_pid" "$owner_started" rena; then
    taskkill //T //F //PID "$owner_pid" >/dev/null 2>&1 || kill -KILL "$owner_pid" 2>/dev/null || true
  fi
  for ((i=0; i<50; i++)); do process_still_owned "$owner_pid" "$owner_started" rena || break; sleep 0.1; done
  if process_still_owned "$owner_pid" "$owner_started" rena; then log "cleanup FAIL：owned PID $owner_pid 仍存活"; return 1; fi
  rm -f "$RENA_OWNER"; RENA_PID=""
}

process_still_owned() { # native pid marker type
  local snapshot marker command
  snapshot="$(process_snapshot "$1" 2>/dev/null || true)"; [ -n "$snapshot" ] || return 1
  marker="${snapshot%%$'\t'*}"; command="${snapshot#*$'\t'}"
  local cmd_re='(^|[\\/]|"|'\''|[[:space:]])rena(\.exe)?("|'\''|[[:space:]]|$)'
  [ "$marker" = "$2" ] && [ "$3" = rena ] \
    && [[ "${command,,}" =~ $cmd_re ]]
}

remove_owned_kafka() {
  local owner
  docker container inspect "$KAFKA_CTR" >/dev/null 2>&1 || return 0
  owner="$(docker container inspect "$KAFKA_CTR" --format '{{ index .Config.Labels "rena.e2e.run" }}' 2>/dev/null || true)"
  [ "$owner" = "$RUN_ID" ] || { log "cleanup FAIL：Kafka 容器非本轮所有，禁止删除（owner=${owner:-missing}）"; return 1; }
  docker rm -f "$KAFKA_CTR" >/dev/null
}

by_exit_cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  if [ $BY_E2E_ACTIVE -eq 1 ]; then cmd_down || rc=1; fi
  exit "$rc"
}
trap by_exit_cleanup EXIT
trap 'exit 130' INT TERM

# 默认图 COUNT(*)（SPARQL JSON → 数值抽取）
q_count() {
  http -X POST "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" \
    -H "Accept: application/sparql-results+json" \
    -d "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }" | \
    sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1
}

# 控制图游标（下一条待消费 offset）
q_cursor() {
  http -X POST "http://127.0.0.1:$PORT/dataset/$DS/sparql" \
    -H "Content-Type: application/sparql-query" \
    -H "Accept: application/sparql-results+json" \
    -d "SELECT ?o WHERE { GRAPH <urn:rena:sys:stream:orders> { ?s <https://rena.dev/stream#offset> ?o } }" | \
    sed -n 's/.*"value"[[:space:]]*:[[:space:]]*"\([0-9]*\)".*/\1/p' | head -1
}

# 轮询等待 COUNT 达期望（默认 60s 上限）
wait_count() { # $1=期望 $2=上限秒
  local want=$1 limit=${2:-60} t=0 c
  while [ $t -lt $limit ]; do
    c=$(q_count)
    if [ "$c" = "$want" ]; then echo "$c"; return 0; fi
    sleep 1; t=$((t+1))
  done
  echo "${c:-timeout}"; return 1
}

# 产 N 条 NT 记录（offset 起点 $2；compression=none——rskafka 无压缩面）
produce() { # $1=条数 $2=序号起点
  local i
  for i in $(seq "$2" $(( $2 + $1 - 1 ))); do
    echo "<http://ex/s$i> <http://ex/p> <http://ex/o$i> ."
  done | docker exec -i $KAFKA_CTR /opt/kafka/bin/kafka-console-producer.sh \
      --bootstrap-server localhost:9092 --topic $TOPIC \
      --producer-property compression.type=none >/dev/null 2>&1
}

rena_start() {
  # 完全脱离调用方管道（nohup + </dev/null——后台驻留进程继承管道写端
  # 会让调用方的 tail/捕获永不 EOF 悬挂，本轮实测坑留档）
  mkdir -p "$RUN_DIR"
  ( cd "$ROOT" || exit 1
    NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
      nohup "$BIN" serve --storage disk --dir "$DATA" --port "$PORT" \
        --dataset-name "$DS" --stream-kafka "$SPEC" >"$LOG" 2>&1 </dev/null & \
    printf '%s\n' $! > "$RUN_DIR/by-rena.pid.tmp"
  ) >/dev/null 2>&1 </dev/null
  local wrapper_pid="$(<"$RUN_DIR/by-rena.pid.tmp")" native_pid=""
  rm -f "$RUN_DIR/by-rena.pid.tmp"
  # owner 记录必须是真正监听端口的 rena 原生 PID（包装 shell 会被 PowerShell
  # 进程视图改写）。用监听端口反查身份，防把错误身份当业务进程。
  for ((i=0; i<30; i++)); do
    native_pid="$(netstat -ano | awk -v p=":$PORT" '$0 ~ p && /LISTENING/ {print $NF; exit}' | tr -d '\r')"
    [ -n "$native_pid" ] && break
    sleep 1
  done
  [ -n "$native_pid" ] || { log "错误：无法从端口 $PORT 反查 rena 进程 PID"; return 1; }
  write_owner "$native_pid" || { kill "$native_pid" 2>/dev/null || true; return 1; }
  local t=0
  while [ $t -lt 30 ]; do
    if http -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null; then return 0; fi
    sleep 1; t=$((t+1))
  done
  log "rena 启动超时"; tail -30 "$LOG" || true; return 1
}

cmd_up() {
  BY_E2E_ACTIVE=1
  cmd_down >/dev/null || exit 1
  if [ "$RENA_SKIP_BUILD" = "1" ]; then
    [ -x "$BIN" ] || { log "错误：RENA_SKIP_BUILD=1 但 RENA_BIN 不可执行：$BIN"; exit 1; }
    log "复用外置二进制（RENA_BIN=$BIN；调用方须保证已含 kafka feature）"
  else
    log "构建 kafka feature 二进制（cargo build -p rena --features kafka）"
    ( cd "$ROOT" && cargo build -p rena --features kafka )
  fi
  mkdir -p "$RUN_DIR"
  remove_owned_kafka >/dev/null 2>&1 || { log "错误：同名 Kafka 容器不属于本轮"; exit 1; }
  log "起 Kafka KRaft 单节点（$KAFKA_IMG）"
  docker run -d --name "$KAFKA_CTR" --label "rena.e2e.run=$RUN_ID" -p "$KAFKA_PORT:9092" \
    -e KAFKA_NODE_ID=1 \
    -e KAFKA_PROCESS_ROLES=broker,controller \
    -e KAFKA_LISTENERS=PLAINTEXT://:9092,CONTROLLER://:9093 \
    -e KAFKA_ADVERTISED_LISTENERS="PLAINTEXT://localhost:$KAFKA_PORT" \
    -e KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER \
    -e KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT \
    -e KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093 \
    -e KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1 \
    $KAFKA_IMG >/dev/null
  log "等 Kafka 就绪"
  local t=0
  until docker exec $KAFKA_CTR /opt/kafka/bin/kafka-topics.sh \
      --bootstrap-server localhost:9092 --list >/dev/null 2>&1; do
    sleep 2; t=$((t+2)); [ $t -ge 90 ] && { log "Kafka 就绪超时"; docker logs --tail 20 $KAFKA_CTR; exit 1; }
  done
  docker exec $KAFKA_CTR /opt/kafka/bin/kafka-topics.sh --bootstrap-server localhost:9092 \
    --create --if-not-exists --topic $TOPIC --partitions 1 --replication-factor 1 >/dev/null
  rm -rf "$DATA"
  log "起 rena（disk $DATA，--stream-kafka $SPEC）"
  rena_start
  log "up 完成：kafka=localhost:$KAFKA_PORT rena=http://127.0.0.1:$PORT/dataset/$DS"
  BY_E2E_ACTIVE=0
}

cmd_down() {
  local failed=0
  rena_stop || failed=1
  remove_owned_kafka || failed=1
  if [ $failed -eq 0 ]; then
    rm -rf "$DATA" "$LOG"
    log "down 完成（本轮容器/进程/数据目录全清）"
  else
    log "down FAIL（所有权不匹配或终止失败；数据/日志证据保持不动）"
  fi
  return $failed
}

cmd_status() {
  docker ps -a --filter name=$KAFKA_CTR --format "kafka: {{.Status}}" || true
  if http -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null; then
    echo "rena: up (port $PORT) 默认图 COUNT=$(q_count) 游标=$(q_cursor)"
  else
    echo "rena: down"
  fi
}

cmd_e2e() {
  BY_E2E_ACTIVE=1
  cmd_status >/dev/null 2>&1 || true
  if ! http -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null; then
    log "rena 未起——先执行 up"; exit 1
  fi

  # ---- W1 真实摄入 ----
  log "W1 产 100 条 → 摄入追平"
  produce 100 0
  if c=$(wait_count 100 90); then pass W1.1 "默认图 COUNT=100（真实 Kafka→rena 摄入）"; else fail W1.1 "COUNT 未达 100（实得 $c）"; fi
  local cur; cur=$(q_cursor)
  if [ "$cur" = "100" ]; then pass W1.2 "控制图游标=100（同事务推进）"; else fail W1.2 "游标≠100（实得 $cur）"; fi

  # ---- W2 死信注入 ----
  log "W2 毒行 + 10 好行"
  echo "this-is-not-rdf poison line !!!" | docker exec -i $KAFKA_CTR \
    /opt/kafka/bin/kafka-console-producer.sh --bootstrap-server localhost:9092 \
    --topic $TOPIC --producer-property compression.type=none >/dev/null 2>&1
  produce 10 100
  if c=$(wait_count 110 60); then pass W2.1 "毒行不阻断——COUNT=110（好行续进）"; else fail W2.1 "COUNT≠110（实得 $c）"; fi
  local dl; dl=$(http -H "Accept: application/n-triples" "http://127.0.0.1:$PORT/dataset/$DS/data?graph=urn:rena:sys:stream:orders:deadletter")
  if echo "$dl" | grep -q "this-is-not-rdf"; then pass W2.2 "死信图含毒行原文（GSP 可审计）"; else fail W2.2 "死信图缺毒行原文"; fi
  # 死信计数器 = 进程级 Prometheus 计数（重启清零——同进程窗口内断言）
  local m2; m2=$(http "http://127.0.0.1:$PORT/\$/metrics")
  echo "$m2" | grep -q 'rena_stream_deadletter_total{name="orders"} 1' \
    && pass W2.3 "deadletter_total=1（毒行记账——同进程窗口）" || fail W2.3 "deadletter_total 缺/值异"

  # ---- W3 kill 恢复 ----
  log "W3 kill rena → 停机窗产 20 条 → 重启续传"
  rena_stop
  produce 20 110
  rena_start
  if c=$(wait_count 130 90); then pass W3.1 "重启续传 COUNT=130（不重不漏）"; else fail W3.1 "COUNT≠130（实得 $c）"; fi
  cur=$(q_cursor)
  if [ "$cur" = "131" ]; then pass W3.2 "游标=131（100+10 好+1 毒+20——毒行亦推进游标）"; else fail W3.2 "游标≠131（实得 $cur）"; fi

  # ---- W4 指标面 ----
  log "W4 /$/metrics 流四指标"
  local m; m=$(http "http://127.0.0.1:$PORT/\$/metrics")
  echo "$m" | grep -q 'rena_stream_records_total{name="orders"}' \
    && pass W4.1 "records_total{name=orders} 可见（重启后新计数窗口）" || fail W4.1 "records_total 缺"
  # 死信计数器断言在 W2.3（同进程窗口）——Prometheus 计数器随进程重启
  # 清零，跨重启不断言（W4 只锁「指标面存在性 + 游标跨重启持续」）
  local rt; rt=$(echo "$m" | sed -n 's/^rena_stream_records_total{name="orders"} \([0-9]*\)$/\1/p' | head -1)
  [ -n "$rt" ] && [ "$rt" -ge 20 ] \
    && pass W4.2 "records_total=$rt ≥ 20（重启后批计数续增）" || fail W4.2 "records_total 值异（$rt）"
  echo "$m" | grep -q 'rena_stream_batch_commit_ms' \
    && pass W4.3 "batch_commit_ms 直方图可见" || fail W4.3 "batch_commit_ms 缺"
  local offset_gauge
  offset_gauge=$(echo "$m" | grep -E '^rena_stream_offset\{[^}]*name="orders"[^}]*\} [0-9]+$' | sed -E 's/.* ([0-9]+)$/\1/' | head -1)
  [ "$offset_gauge" = "131" ] \
    && pass W4.4 "offset gauge=131（下一待消费 offset；130 条已提交 + 毒行推进）" \
    || fail W4.4 "offset gauge 缺/值异：$(echo "$m" | grep rena_stream_offset | head -2)"

  echo
  log "E2E RESULT: $([ $FAIL_N -eq 0 ] && echo PASS || echo FAIL) ($PASS_N/$((PASS_N+FAIL_N)))"
  if [ $FAIL_N -gt 0 ]; then
    log "---- rena 日志尾 ----"; tail -30 "$LOG" || true
    log "---- kafka 日志尾 ----"; docker logs --tail 15 $KAFKA_CTR || true
    exit 1
  fi
}

case "${1:-}" in
  up) cmd_up ;; down) cmd_down ;; status) cmd_status ;; e2e) cmd_e2e ;;
  *) echo "用法：$0 up|down|status|e2e"; exit 2 ;;
esac
