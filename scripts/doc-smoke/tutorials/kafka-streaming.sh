#!/usr/bin/env bash
# doc-smoke: docs/user-guide/howto/kafka-streaming.md —— 教程「逐步实操/验证」段断言实测。
# 端口 3114（rena）+ 3115（Kafka 宿主映射）（本组专属 3111~3119）；
# 产物落 target/doc-smoke/kafka-streaming/。Docker 资源带 label rena.docsmoke=g1。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost
export no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG=kafka-streaming
PORT=3114
KAFKA_PORT=3115
BASE="http://127.0.0.1:$PORT"
DS=stream-demo
STREAM=orders
TOPIC=orders
SPEC="$STREAM=127.0.0.1:$KAFKA_PORT/$TOPIC?format=ntriples&batch=50"
WORK="$ROOT/target/doc-smoke/$SLUG"
LOG="$WORK/rena.log"
OWNER="$WORK/rena.owner"
DATA="$WORK/disk-data"
KAFKA_CTR="doc-smoke-g1-kafka"
KAFKA_IMG=apache/kafka:4.1.0
mkdir -p "$WORK"

PASS_N=0
FAIL_N=0
pass() { PASS_N=$((PASS_N+1)); echo "  [$1] PASS  $2"; }
fail() { FAIL_N=$((FAIL_N+1)); echo "  [$1] FAIL  $2"; }
http() { curl -sS "$@"; }
docker() { MSYS_NO_PATHCONV=1 command docker "$@"; }

# ---------- rena 进程管理（形态抄 scripts/by-stream-e2e.sh） ----------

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
      --stream-kafka "$SPEC" >"$LOG" 2>&1 </dev/null &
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

remove_owned_kafka() {
  local owner n
  n=$(docker ps -aq --filter "name=^/$KAFKA_CTR$" | wc -l | tr -d ' ')
  [ "$n" = "0" ] && return 0
  owner="$(docker container inspect "$KAFKA_CTR" --format '{{ index .Config.Labels "rena.docsmoke" }}' 2>/dev/null || true)"
  [ "$owner" = "g1" ] || { echo "清理 FAIL：容器 $KAFKA_CTR 非本脚本所有（label=$owner）"; return 1; }
  docker rm -f "$KAFKA_CTR" >/dev/null
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  rena_stop || rc=1
  remove_owned_kafka || rc=1
  local leftovers
  leftovers=$(docker ps -aq --filter label=rena.docsmoke=g1)
  [ -z "$leftovers" ] || { docker rm -f $leftovers >/dev/null 2>&1 || true; }
  if [ -n "$(listen_pid "$PORT")" ] || [ -n "$(listen_pid "$KAFKA_PORT")" ]; then
    echo "清理 FAIL：端口 $PORT/$KAFKA_PORT 仍被占用"; rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---------- 业务小件 ----------

q_count() { # 默认图 COUNT（jq 取值）
  http -X POST "$BASE/dataset/$DS/sparql" -H 'Content-Type: application/sparql-query' \
    -H 'Accept: application/sparql-results+json' \
    -d 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' | jq -r '.results.bindings[0].c.value'
}

q_cursor() { # 控制图游标（下一条待消费 offset）
  http -X POST "$BASE/dataset/$DS/sparql" -H 'Content-Type: application/sparql-query' \
    -H 'Accept: application/sparql-results+json' \
    -d "SELECT ?o WHERE { GRAPH <urn:rena:sys:stream:$STREAM> { ?s <https://rena.dev/stream#offset> ?o } }" \
    | jq -r '.results.bindings[0].o.value'
}

wait_count() { # $1=期望 $2=上限秒
  local want=$1 limit=${2:-90} t=0 c
  while [ $t -lt $limit ]; do
    c=$(q_count)
    if [ "$c" = "$want" ]; then echo "$c"; return 0; fi
    sleep 1; t=$((t+1))
  done
  echo "${c:-timeout}"; return 1
}

produce() { # $1=条数 $2=序号起点（compression.type=none——rskafka 无压缩面）
  local i
  for i in $(seq "$2" $(( $2 + $1 - 1 ))); do
    echo "<http://ex/s$i> <http://ex/p> <http://ex/o$i> ."
  done | MSYS_NO_PATHCONV=1 timeout 60 docker exec -i "$KAFKA_CTR" \
      /opt/kafka/bin/kafka-console-producer.sh \
      --bootstrap-server localhost:29092 --topic "$TOPIC" \
      --producer-property compression.type=none >/dev/null 2>&1
}

# ---------- 1) 起 Kafka（KRaft 单节点；双监听器形态） ----------
# by-stream-e2e.sh 用宿主=容器同端口 9092（单 advertised 即双端可达）；本组
# Kafka 占组内端口 3115（宿主）——须双监听器：EXTERNAL advertised localhost:3115
# （宿主 rena/rskafka 消费面）+ PLAINTEXT advertised localhost:29092（容器内
# topics/console 工具面）。单 advertised localhost:3115 会让容器内工具在
# metadata 阶段被重定向到容器内不存在的 3115 而无限挂起（实测坑留档）。

[ -x "$BIN" ] || { echo "错误：$BIN 不存在"; exit 1; }

remove_owned_kafka >/dev/null 2>&1 || true
echo "[info] 起 Kafka $KAFKA_IMG（宿主 $KAFKA_PORT -> EXTERNAL 9092；容器内 PLAINTEXT 29092）"
docker run -d --name "$KAFKA_CTR" --label rena.docsmoke=g1 -p "$KAFKA_PORT:9092" \
  -e KAFKA_NODE_ID=1 \
  -e KAFKA_PROCESS_ROLES=broker,controller \
  -e KAFKA_LISTENERS=PLAINTEXT://:29092,EXTERNAL://:9092,CONTROLLER://:9093 \
  -e KAFKA_ADVERTISED_LISTENERS="PLAINTEXT://localhost:29092,EXTERNAL://localhost:$KAFKA_PORT" \
  -e KAFKA_INTER_BROKER_LISTENER_NAME=PLAINTEXT \
  -e KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER \
  -e KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT,EXTERNAL:PLAINTEXT \
  -e KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093 \
  -e KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1 \
  "$KAFKA_IMG" >/dev/null

# 容器内工具一律 --bootstrap-server localhost:29092（advertised 面容器内可达）；
# 探针带 timeout 护栏（ advertised 不通时 kafka-topics 会无限重试——不再悬挂）。
k_in_container() { # $@ = kafka 工具参数
  MSYS_NO_PATHCONV=1 timeout 25 docker exec "$KAFKA_CTR" "$@"
}

t=0
until k_in_container /opt/kafka/bin/kafka-topics.sh \
    --bootstrap-server localhost:29092 --list >/dev/null 2>&1; do
  sleep 2; t=$((t+2)); [ $t -ge 120 ] && { echo "错误：Kafka 就绪超时"; docker logs --tail 20 "$KAFKA_CTR"; exit 1; }
done
k_in_container /opt/kafka/bin/kafka-topics.sh --bootstrap-server localhost:29092 \
  --create --if-not-exists --topic "$TOPIC" --partitions 1 --replication-factor 1 >/dev/null

# ---------- 2) 起 rena（disk + --stream-kafka） ----------

rm -rf "$DATA"
rena_start

[ "$(http "$BASE/\$/health" | jq -r .status)" = "ok" ] \
  && pass kf.1 '/$/health -> status=ok' \
  || fail kf.1 "health 实得：$(http "$BASE/\$/health" | head -c 120)"

# ---------- W1：真实摄入 100 条 ----------

produce 100 0
if c=$(wait_count 100 90); then
  pass kf.2 "W1.1 默认图 COUNT=100（Kafka→rena 真实摄入）"
else
  fail kf.2 "COUNT 未达 100（实得 $c）"
fi
cur=$(q_cursor)
[ "$cur" = "100" ] \
  && pass kf.3 "W1.2 控制图游标 offset=100（同事务推进）" \
  || fail kf.3 "游标实得：$cur（期望 100）"

# ---------- W2：毒行死信 + 好行续进 ----------

echo "this-is-not-rdf poison line !!!" | MSYS_NO_PATHCONV=1 timeout 60 docker exec -i "$KAFKA_CTR" \
  /opt/kafka/bin/kafka-console-producer.sh --bootstrap-server localhost:29092 \
  --topic "$TOPIC" --producer-property compression.type=none >/dev/null 2>&1
produce 10 100
if c=$(wait_count 110 60); then
  pass kf.4 "W2.1 毒行不阻断——COUNT=110（好行续进）"
else
  fail kf.4 "COUNT≠110（实得 $c）"
fi
dl=$(http -H "Accept: application/n-triples" \
  "$BASE/dataset/$DS/data?graph=urn:rena:sys:stream:$STREAM:deadletter")
if echo "$dl" | grep -q "this-is-not-rdf"; then
  pass kf.5 "W2.2 死信图含毒行原文（GSP 可审计）"
else
  fail kf.5 "死信图缺毒行原文：$(echo "$dl" | head -c 200)"
fi
echo "$dl" | grep -q "deadletterOffset" && echo "$dl" | grep -q "stream#error" \
  && pass kf.6 "W2.3 死信条目含 offset/error 谓语（四谓语布局）" \
  || fail kf.6 "死信条目谓语不全：$(echo "$dl" | head -c 300)"
m2=$(http "$BASE/\$/metrics")
echo "$m2" | grep -q "rena_stream_deadletter_total{name=\"$STREAM\"} 1" \
  && pass kf.7 "W2.4 deadletter_total=1（同进程窗口计数）" \
  || fail kf.7 "deadletter 指标实得：$(echo "$m2" | grep rena_stream_deadletter || echo 缺)"

# ---------- W3：kill -> 停机窗产 20 条 -> 重启续传 ----------

rena_stop
produce 20 110
rena_start
if c=$(wait_count 130 90); then
  pass kf.8 "W3.1 重启续传 COUNT=130（不重不漏）"
else
  fail kf.8 "COUNT≠130（实得 $c）"
fi
cur=$(q_cursor)
[ "$cur" = "131" ] \
  && pass kf.9 "W3.2 游标=131（100+10 好+1 毒+20——毒行亦推进）" \
  || fail kf.9 "游标实得：$cur（期望 131）"

# ---------- W4：指标面 ----------

m=$(http "$BASE/\$/metrics")
rt=$(echo "$m" | sed -n "s/^rena_stream_records_total{name=\"$STREAM\"} \([0-9]*\)$/\1/p" | head -1)
[ -n "$rt" ] && [ "$rt" -ge 20 ] \
  && pass kf.10 "W4.1 records_total=$rt ≥ 20（重启后新计数窗口）" \
  || fail kf.10 "records_total 实得：$rt"
echo "$m" | grep -q "rena_stream_batch_commit_ms" \
  && pass kf.11 "W4.2 batch_commit_ms 直方图可见" \
  || fail kf.11 "batch_commit_ms 缺"
off_g=$(echo "$m" | grep -E "^rena_stream_offset\{[^}]*name=\"$STREAM\"[^}]*\} [0-9]+$" | sed -E 's/.* ([0-9]+)$/\1/' | head -1)
[ "$off_g" = "131" ] \
  && pass kf.12 "W4.3 offset gauge=131（跨重启持续）" \
  || fail kf.12 "offset gauge 实得：$off_g"

# ---------- 收尾 ----------

rena_stop
remove_owned_kafka
echo
TOTAL=$((PASS_N + FAIL_N))
echo "SMOKE $SLUG $([ $FAIL_N -eq 0 ] && echo PASS || echo FAIL) ($PASS_N/$TOTAL)"
[ $FAIL_N -eq 0 ]
