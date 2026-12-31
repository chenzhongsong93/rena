#!/usr/bin/env bash
# bv-backup-e2e.sh — 批 BV「备份恢复 PITR」e2e harness（spec 预注册 W1~W6，本脚本承载 W1~W4）。
#
# 用法：bv-backup-e2e.sh e2e|down
#   e2e    W1~W4 验收断言全跑（spec §2 验收矩阵，断言语义按实现源码核对后定稿）：
#     W1 在线备份不停服（单机容器 + 后台写循环期间 POST backup → 备份成功 + 写继续 + COUNT 单调增）
#     W2 全量恢复（停写后静止备份 → rena restore --dir /data2 → 起新服 →
#        COUNT = 备份点精确等值〔响应 JSON 无 count 字段——静止备份点 = 终态精确已知〕
#        + 恢复库写读 roundtrip）
#     W3 PITR（备份点后写 5 条 → 二备 → restore --txid = 备份 2 点全量恢复
#        + 超界 --txid fail-closed 拒绝；中间点窗口由库层 BV-002/STO-126 承载——
#        见「形态注记」）
#     W4 集群→单机降级（3 节点 compose 写 N 条 → follower 备份被拒〔409 NotLeader〕→
#        leader 备份 → 全集群 down → 单机 restore → COUNT 一致）
#   down    清理全部容器/卷（军规：探针用后删）
#
# W5（单机零退化）/ W6 说明（不在本脚本）：
#   - W5 单机零退化由单测 + workspace 全量 + 九门禁 + 既有 GSP/update/SHACL 集成回归承载
#     （不涉备份路径行为逐字不变——bu-cluster-e2e.sh V5 段另有单机 roundtrip 锚）；
#   - W6（compose：集群写 → 备份 → kill 全集群 → 恢复单机 → 数据一致）与 W4 场景同构，
#     实跑面即本脚本 W4 段；验收登记见测试设计批 BV 段 INT-209~212 断言锚。
#
# 断言输出：每步 [Wx.y] PASS/FAIL + 末尾 "E2E RESULT: PASS/FAIL (n/m)"；
# FAIL 即 dump 相关容器日志尾部。
#
# 实跑前置：镜像须含批 BV 代码（restore 子命令 + --backup-dir + backup 端点）——
# 本地 rena:bu-e2e 为批 BU 构建不含备份面，主会话实现收口后重建：
#   docker build -t rena:bu-e2e -f infra/docker/Dockerfile .
#
# 环境注意（批 S2/BR 教训，同 bu-cluster-e2e.sh）：
#   - Windows 系统代理劫持 127.0.0.1 —— 全部 curl 前置 NO_PROXY（经 http() 单源包装）；
#   - Turtle/SPARQL 载荷一律 PREFIX 关键字形式（@prefix 行首 @ 会被 curl -d 当文件引用）；
#   - W4 复用 infra/docker/cluster-compose.yml，但 override 将容器/卷/network
#     改为 RUN_ID 命名并加 owner label；宿主端口经
#     RENA_BU_PORT_N{1,2,3} 覆盖（本脚本用 3051-3053，避开 bu 的 3031-3038 与单机段 3041-3043）。
#
# 形态注记（2026-09-03 实现源码核对后定稿）：
#   - backup 端点响应 JSON = {"dataset","file","maxTxid"}（无 count 字段）——脚本
#     W1.1 经 json_pick 提取 maxTxid（.maxTxid 首位，余键防御）；备份点 COUNT 无 JSON
#     来源 ⇒ W2 改用「静止备份」精确断言（停写循环后备份点 COUNT = 终态精确已知）；
#   - （2026-09-03 收口回改）backup_to 已调整为**不刷新 checkpoint 代**（持
#     checkpoint_lock 打包当前正式快照体 + 完整增量段——PITR 窗 = [上次
#     checkpoint, 备份点]）⇒ W3 按任务字面形态锁定：restore bv2 --txid txid_1
#     → COUNT = 备份 1 点状态（中间点端到端可达）；
#   - 非 leader 备份 = 409 NotLeader 带 hint（W4.2 断言 ^[45] 兼容）；
#   - restore T > max_txid 检查先于任何落盘（零残留）——W3.4 负例安全。
set -euo pipefail
# Git Bash（MSYS）会把传给 docker 的 POSIX 绝对路径转换成 Windows 路径
#（/data → D:/dev_tools/Git/data——首轮实跑根因）。**仅 docker 调用局部关闭**
#（全局 export 会连带关掉 curl 的 /dev/null→nul 设备映射——探活恒败）：
docker() { MSYS_NO_PATHCONV=1 command docker "$@"; }

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
COMPOSE="$ROOT/infra/docker/cluster-compose.yml"
RUN_ID_RAW="${RENA_E2E_RUN_ID:-bv-standalone}"
RUN_ID="$(printf '%s' "$RUN_ID_RAW" | tr -cs 'A-Za-z0-9_.-' '-')"
RUN_ID="${RUN_ID#-}"; RUN_ID="${RUN_ID%-}"
RUN_TOKEN="$(printf '%s' "${RUN_ID:0:32}" | tr '[:upper:]' '[:lower:]')"
RUN_DIR="${RENA_E2E_RUN_DIR:-$ROOT/target/bv-e2e-run}"
OVERRIDE_FILE="$RUN_DIR/rena-bv-cluster-override.yml"
COMPOSE_OWNER="$RUN_DIR/bv-compose.resource"
PROJECT="rena-bv-$RUN_TOKEN"
IMAGE=rena:bu-e2e
DS=default
NAMESPACE="http://rena-bv/e#"

PASS_N=0
FAIL_N=0
BV_E2E_ACTIVE=0
LAST_STAGE=""
WRITER_PID=""
WRITER_OWNER="$RUN_DIR/bv-writer.owner"

# ---- 容器/卷命名（RUN_ID + rena-bv- 前缀军规）----
C_SINGLE="rena-bv-$RUN_TOKEN-single"
C_REST2="rena-bv-$RUN_TOKEN-restored2"
C_REST3="rena-bv-$RUN_TOKEN-restored3"
C_REST3X="rena-bv-$RUN_TOKEN-restore-3x"
C_CLREST="rena-bv-$RUN_TOKEN-cl-restored"
C_N1="rena-bv-$RUN_TOKEN-n1"; C_N2="rena-bv-$RUN_TOKEN-n2"; C_N3="rena-bv-$RUN_TOKEN-n3"
V_SINGLE="rena-bv-$RUN_TOKEN-single-data"
V_BACKUPS="rena-bv-$RUN_TOKEN-backups"
V_REST2="rena-bv-$RUN_TOKEN-restore-2"
V_REST3="rena-bv-$RUN_TOKEN-restore-3"
V_REST3X="rena-bv-$RUN_TOKEN-restore-3x"
V_CLBACKUP="rena-bv-$RUN_TOKEN-cl-backups"
V_CLREST="rena-bv-$RUN_TOKEN-cl-restore"
V_N1="rena-bv-$RUN_TOKEN-n1-data"; V_N2="rena-bv-$RUN_TOKEN-n2-data"; V_N3="rena-bv-$RUN_TOKEN-n3-data"
N_CLUSTER="rena-bv-$RUN_TOKEN-net"

# ---- 端口（单机 3041 / W2 恢复 3042 / W3 PITR 恢复 3043 / W4 集群 3051-3053，各带备用）----
P_S1=3041;  P_S1B=3061
P_R2=3042;  P_R2B=3046
P_R3=3043;  P_R3B=3047
CL_PORTS_MAIN=(3051 3052 3053)
CL_PORTS_ALT=(3056 3057 3058)
P_CLREST=3054; P_CLRESTB=3059

log() { echo "[bv-e2e] $*"; }
pass() { PASS_N=$((PASS_N+1)); echo "  [$1] PASS  $2"; }
fail() { FAIL_N=$((FAIL_N+1)); echo "  [$1] FAIL  $2"; }

# curl 单源（NO_PROXY 前置——劫持教训）
http() { NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost curl -s "$@"; }

port_free() { ! (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

# 端口选择：首选空闲用首选，否则备用，均占返回空
pick_port() { # $1=首选 $2=备用
  if port_free "$1"; then echo "$1"
  elif port_free "$2"; then log "注意：$1 被占，改用备用 $2"; echo "$2"
  else echo ""; fi
}

require_image() {
  docker image inspect "$IMAGE" >/dev/null 2>&1 && return 0
  log "错误：镜像 $IMAGE 不存在（且须为含批 BV 备份代码的重建版——批 BU 构建不含 restore/--backup-dir/backup 端点）。"
  log "构建：docker build -t $IMAGE -f infra/docker/Dockerfile .（容器内 release 编译首跑 ~1-2h；cargo cache mount 命中时分钟级）"
  exit 1
}

require_jq() {
  command -v jq >/dev/null 2>&1 && return 0
  log "错误：需要 jq（COUNT/backup JSON 断言提取）"; exit 1
}

compose() { env -u MSYS_NO_PATHCONV docker compose -p "$PROJECT" -f "$COMPOSE" -f "$OVERRIDE_FILE" "$@"; }
bv_compose() { compose "$@"; }

write_compose_owner() {
  local temporary="$COMPOSE_OWNER.tmp.$$"
  mkdir -p "$RUN_DIR"
  printf 'schemaVersion=1\nrunId=%s\npid=%s\nstartedMarker=epoch:%s\ntype=docker-compose\n' \
    "$RUN_ID" "$$" "$(date +%s)" > "$temporary"
  mv -f "$temporary" "$COMPOSE_OWNER"
}

compose_is_owned() {
  local key value owner_run=""
  [ -f "$COMPOSE_OWNER" ] || return 1
  while IFS='=' read -r key value; do [ "$key" = runId ] && owner_run=$value; done < "$COMPOSE_OWNER"
  [ "$owner_run" = "$RUN_ID" ]
}

remove_owned_container() {
  local name=$1 owner
  docker container inspect "$name" >/dev/null 2>&1 || return 0
  owner="$(docker container inspect "$name" --format '{{ index .Config.Labels "rena.e2e.run" }}' 2>/dev/null || true)"
  [ "$owner" = "$RUN_ID" ] || { log "cleanup FAIL：容器 $name 非本轮所有（owner=${owner:-missing}）"; return 1; }
  docker rm -f "$name" >/dev/null
}

ensure_owned_volume() {
  local name=$1 owner
  if docker volume inspect "$name" >/dev/null 2>&1; then
    owner="$(docker volume inspect "$name" --format '{{ index .Labels "rena.e2e.run" }}' 2>/dev/null || true)"
    [ "$owner" = "$RUN_ID" ] || { log "资源 FAIL：volume $name 非本轮所有（owner=${owner:-missing}）"; return 1; }
  else
    docker volume create --label "rena.e2e.run=$RUN_ID" "$name" >/dev/null
  fi
}

remove_owned_volume() {
  local name=$1 owner
  docker volume inspect "$name" >/dev/null 2>&1 || return 0
  owner="$(docker volume inspect "$name" --format '{{ index .Labels "rena.e2e.run" }}' 2>/dev/null || true)"
  [ "$owner" = "$RUN_ID" ] || { log "cleanup FAIL：volume $name 非本轮所有（owner=${owner:-missing}）"; return 1; }
  docker volume rm "$name" >/dev/null
}

remove_owned_network() {
  local name=$1 owner
  docker network inspect "$name" >/dev/null 2>&1 || return 0
  owner="$(docker network inspect "$name" --format '{{ index .Labels "rena.e2e.run" }}' 2>/dev/null || true)"
  [ "$owner" = "$RUN_ID" ] || { log "cleanup FAIL：network $name 非本轮所有（owner=${owner:-missing}）"; return 1; }
  docker network rm "$name" >/dev/null
}

# ---- 单机观测原语 ----

# COUNT(*)（失败/非数值输出空串——恒返回 0：调用点裸赋值不触 set -e）
count_at() { # $1=port
  local out
  out=$(http -X POST "http://localhost:$1/dataset/$DS/query" \
    -H "Content-Type: application/sparql-query" \
    --data-binary 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' 2>/dev/null) || { echo ""; return 0; }
  echo "$out" | jq -r '.results.bindings[0].c.value // empty' 2>/dev/null || true
}

# 轮询端口 COUNT == expected；超时返回非零
wait_count_at() { # $1=port $2=expected $3=timeout_s
  local p=$1 want=$2 timeout=$3 i c
  for ((i=0; i<timeout; i++)); do
    c="$(count_at "$p")"
    [ "$c" = "$want" ] && return 0
    sleep 1
  done
  return 1
}

# 等 /$/ping 可达
wait_ready() { # $1=port $2=timeout_s
  local i
  for ((i=0; i<$2; i++)); do
    http -o /dev/null "http://localhost:$1/\$/ping" 2>/dev/null && return 0
    sleep 1
  done
  return 1
}

# 生成 SPARQL INSERT DATA（PREFIX 形式——避开 curl @ 前缀冲突，批 BR 教训）
gen_insert() { # $1=from $2=to $3=tag
  local i
  echo "PREFIX e: <$NAMESPACE>"
  echo "INSERT DATA {"
  for ((i=$1; i<=$2; i++)); do
    echo "  e:v$i e:p \"$3\" ."
  done
  echo "}"
}

# 单机写入（HTTP 204 断言）；失败时输出 body 到 stderr
write_at() { # $1=port $2=from $3=to $4=tag（宽限重试 ×3：leader 刚当选的
  # no-op 提交窗口/选举抖动——「选举中可重试」是产品语义，harness 如实表达）
  local p=$1 payload body_file code try
  payload="$(gen_insert "$2" "$3" "$4")"
  for try in 1 2 3; do
    body_file="$(mktemp)"
    code=$(http -o "$body_file" -w "%{http_code}" -X POST "http://localhost:$p/dataset/$DS/update"       -H "Content-Type: application/sparql-update"       --data-binary "$payload" 2>/dev/null) || { rm -f "$body_file"; sleep 3; continue; }
    if [ "$code" = "204" ]; then
      rm -f "$body_file"
      return 0
    fi
    echo "      写失败 HTTP $code（第 $try 次）：$(head -c 400 "$body_file")" >&2
    rm -f "$body_file"
    sleep 3
  done
  return 1
}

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
    printf '%s\n' "$output"; return 0
  fi
  [ -r "/proc/$pid/stat" ] && [ -r "/proc/$pid/cmdline" ] || return 1
  stat="$(<"/proc/$pid/stat")"; rest="${stat##*) }"; read -r -a fields <<< "$rest"
  marker="${fields[19]:-}"; [ -n "$marker" ] || return 1
  command="$(tr '\0' ' ' < "/proc/$pid/cmdline")"
  printf 'proc:%s\t%s\n' "$marker" "$command"
}

write_writer_owner() {
  local shell_pid=$1 pid="" snapshot="" marker temporary="$WRITER_OWNER.tmp.$$" i
  for ((i=0; i<40; i++)); do
    pid="$(native_pid "$shell_pid" 2>/dev/null || true)"
    [ -n "$pid" ] && snapshot="$(process_snapshot "$pid" 2>/dev/null || true)"
    [ -n "$snapshot" ] && break; sleep 0.05
  done
  [ -n "$snapshot" ] || return 1
  marker="${snapshot%%$'\t'*}"
  mkdir -p "$RUN_DIR"
  printf 'schemaVersion=1\nrunId=%s\npid=%s\nstartedMarker=%s\ntype=bv-writer\nshellPid=%s\n' \
    "$RUN_ID" "$pid" "$marker" "$shell_pid" > "$temporary"
  mv -f "$temporary" "$WRITER_OWNER"
}

# 后台写循环（在线备份负载面——每 0.2s 一条，主语唯一递增保证 COUNT 单调增）
start_writer() { # $1=port
  local p=$1
  (
    i=2000
    while :; do
      http -o /dev/null -X POST "http://localhost:$p/dataset/$DS/update" \
        -H "Content-Type: application/sparql-update" \
        --data-binary "PREFIX e: <$NAMESPACE>
INSERT DATA { e:w$i e:p \"writer\" . }" 2>/dev/null || true
      i=$((i+1))
      sleep 0.2
    done
  ) >/dev/null 2>&1 &
  WRITER_PID=$!
  write_writer_owner "$WRITER_PID" || { kill "$WRITER_PID" 2>/dev/null || true; return 1; }
}

writer_still_owned() { # native pid marker
  local snapshot marker command
  snapshot="$(process_snapshot "$1" 2>/dev/null || true)"; [ -n "$snapshot" ] || return 1
  marker="${snapshot%%$'\t'*}"; command="${snapshot#*$'\t'}"
  [ "$marker" = "$2" ] && [[ "${command,,}" == *"bv-backup-e2e.sh"* ]]
}

stop_writer() {
  local key value owner_run="" owner_pid="" owner_started="" owner_type="" snapshot marker command i failed=0
  if [ -f "$WRITER_OWNER" ]; then
    while IFS='=' read -r key value; do
      case "$key" in runId) owner_run=$value;; pid) owner_pid=$value;; startedMarker) owner_started=$value;; type) owner_type=$value;; esac
    done < "$WRITER_OWNER"
    if [ "$owner_run" != "$RUN_ID" ] || ! [[ "$owner_pid" =~ ^[0-9]+$ ]] \
       || [ -z "$owner_started" ] || [ "$owner_type" != bv-writer ]; then
      log "cleanup FAIL：writer owner record 不完整/非本轮，禁止终止"
      return 1
    fi
    snapshot="$(process_snapshot "$owner_pid" 2>/dev/null || true)"
    if [ -n "$snapshot" ]; then
      marker="${snapshot%%$'\t'*}"; command="${snapshot#*$'\t'}"
      if [ "$marker" != "$owner_started" ] || ! [[ "${command,,}" == *"bv-backup-e2e.sh"* ]]; then
        log "cleanup FAIL：writer PID 创建标记/命令不匹配，禁止误杀（$command）"
        return 1
      fi
      if command -v taskkill >/dev/null 2>&1; then
        # 包装 shell 是本轮脚本子进程；/T 清其 curl/sleep 子树，防后台写循环残留。
        taskkill //T //F //PID "$owner_pid" >/dev/null 2>&1 || true
      else
        kill -TERM "$owner_pid" 2>/dev/null || true
        kill -KILL "$owner_pid" 2>/dev/null || true
      fi
      for ((i=0; i<50; i++)); do writer_still_owned "$owner_pid" "$owner_started" || break; sleep 0.1; done
      writer_still_owned "$owner_pid" "$owner_started" && failed=1
    fi
    [ $failed -eq 0 ] && rm -f "$WRITER_OWNER"
  fi
  if [ -n "${WRITER_PID:-}" ]; then wait "$WRITER_PID" 2>/dev/null || true; fi
  WRITER_PID=""
  return $failed
}

# ---- 备份/恢复原语 ----

# POST /$/datasets/{ds}/backup?to=<文件名> → 设 BACKUP_CODE/BACKUP_BODY
do_backup() { # $1=port $2=文件名
  local body_file
  body_file="$(mktemp)"
  BACKUP_CODE=$(http -o "$body_file" -w "%{http_code}" -X POST \
    "http://localhost:$1/\$/datasets/$DS/backup?to=$2" 2>/dev/null) || BACKUP_CODE="ERR"
  BACKUP_BODY="$(cat "$body_file" 2>/dev/null || true)"
  rm -f "$body_file"
}

# 依次尝试候选 jq 键路径，首个非空非 null 输出；全 miss 返回非零（形态核对点——见头部注记）
json_pick() { # $1=json $2...=候选 jq 路径
  local j=$1 p v
  shift
  for p in "$@"; do
    v=$(echo "$j" | jq -r "$p // empty" 2>/dev/null) || continue
    if [ -n "$v" ] && [ "$v" != "null" ]; then echo "$v"; return 0; fi
  done
  return 1
}

# rena restore（容器化：ENTRYPOINT 固定 rena，参数数组覆盖）
# $1=备份卷 $2=备份文件名 $3=目标卷 $4=目标容器内路径 $5...=附加参数（--txid N）
do_restore() {
  local bvol=$1 bfile=$2 dvol=$3 ddir=$4
  shift 4
  docker run --rm --label "rena.e2e.run=$RUN_ID" \
    -v "$bvol:/backups:ro" -v "$dvol:$ddir" "$IMAGE" \
    restore --backup "/backups/$bfile" --dir "$ddir" "$@"
}

# FAIL 诊断 dump
dump_diag() { # $1...=容器名
  local c
  echo "  ---- 诊断 dump（$LAST_STAGE 触发）----"
  for c in "$@"; do
    docker logs --tail 15 "$c" 2>&1 | sed "s/^/  [$c-log] /" || true
  done
  echo "  ------------------------------------"
}

# 幂等静默清理（cmd_down 与 e2e 开头共用）
cleanup_all() {
  local failed=0 resource
  stop_writer || failed=1
  # W4 段成功后 override 已被 e2e 流程自删（"用后删"）；此时 compose down 必因
  # 文件缺失失败，须跳过 compose 路径，改走下方 ownership 校验的逐项清理。
  if compose_is_owned && [ -f "$OVERRIDE_FILE" ]; then
    compose down -v --remove-orphans >/dev/null 2>&1 || failed=1
  elif ! compose_is_owned \
       && { docker container inspect "$C_N1" >/dev/null 2>&1 \
         || docker container inspect "$C_N2" >/dev/null 2>&1 \
         || docker container inspect "$C_N3" >/dev/null 2>&1; }; then
    log "cleanup FAIL：compose owner 缺失/非本轮，禁止 down"
    failed=1
  fi
  for resource in "$C_N1" "$C_N2" "$C_N3" "$C_SINGLE" "$C_REST2" "$C_REST3" "$C_REST3X" "$C_CLREST"; do
    remove_owned_container "$resource" || failed=1
  done
  for resource in "$V_SINGLE" "$V_BACKUPS" "$V_REST2" "$V_REST3" "$V_REST3X" "$V_CLBACKUP" "$V_CLREST" "$V_N1" "$V_N2" "$V_N3"; do
    remove_owned_volume "$resource" || failed=1
  done
  remove_owned_network "$N_CLUSTER" || failed=1
  if [ $failed -eq 0 ]; then rm -f "$OVERRIDE_FILE" "$COMPOSE_OWNER"; fi
  return $failed
}

bv_exit_cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  if [ $BV_E2E_ACTIVE -eq 1 ]; then cleanup_all || rc=1; fi
  exit "$rc"
}
trap bv_exit_cleanup EXIT
trap 'exit 130' INT TERM

finish_e2e() {
  stop_writer || true
  local total=$((PASS_N+FAIL_N))
  echo "======================================"
  if [ $FAIL_N -eq 0 ]; then
    echo "E2E RESULT: PASS ($PASS_N/$total)"
  else
    echo "E2E RESULT: FAIL ($PASS_N/$total)"
  fi
  echo "======================================"
  [ $FAIL_N -eq 0 ]
}

# ---- 集群观测原语（端口参数版——W4 段用）----

cluster_status() { # $1=port（失败输出空串——调用方防御）
  http "http://localhost:$1/\$/cluster/status" 2>/dev/null || true
}

node_is_leader() { # $1=port
  local st; st="$(cluster_status "$1")"
  [ -n "$st" ] || return 1
  [ "$(echo "$st" | jq -r '.groups[0].isLeader // false')" = "true" ]
}

wait_leader_port() { # $1=timeout_s $2...=ports → echo leader 端口；超时返回非零
  local timeout=$1; shift
  local i p
  for ((i=0; i<timeout; i++)); do
    for p in "$@"; do
      if node_is_leader "$p"; then echo "$p"; return 0; fi
    done
    sleep 1
  done
  return 1
}

# ---- 子命令 ----

cmd_down() {
  cleanup_all
  log "清理完成（容器 + 卷 rena-bv-* + 集群 rena-bu-* + override 临时文件）"
}

cmd_e2e() {
  require_image
  require_jq
  BV_E2E_ACTIVE=1
  PASS_N=0; FAIL_N=0

  # 干净起点（仅清同一 runId）+ 预建带 owner label 的全部 named volume。
  cleanup_all
  local resource
  for resource in "$V_SINGLE" "$V_BACKUPS" "$V_REST2" "$V_REST3" "$V_REST3X" "$V_CLBACKUP" "$V_CLREST"; do
    ensure_owned_volume "$resource" || { log "volume owner 建立失败：$resource"; return 1; }
  done

  # 备份点记录（W2/W3 对照基准——来自 backup 响应 JSON maxTxid）
  local txid_1=""
  local final_count="" count_after_5=""

  # ================= W1 在线备份不停服（单机） =================
  LAST_STAGE="W1"
  echo "== W1 在线备份不停服（单机容器 + 后台写循环） =="
  local p_s1=""
  p_s1="$(pick_port "$P_S1" "$P_S1B")"
  if [ -z "$p_s1" ]; then
    fail "W1.0" "端口 $P_S1/$P_S1B 均被占，无法起单机容器"
    finish_e2e; return
  fi
  docker run -d --name "$C_SINGLE" --label "rena.e2e.run=$RUN_ID" -p "$p_s1":3030 \
    -v "$V_SINGLE":/data -v "$V_BACKUPS":/backups \
    "$IMAGE" serve --storage disk --dir /data --dataset-name "$DS" --port 3030 --backup-dir /backups >/dev/null

  if wait_ready "$p_s1" 30; then
    # 预写基数 + 启动写循环
    write_at "$p_s1" 1 20 seed
    start_writer "$p_s1"
    sleep 1
    local count_a="" count_b=""
    count_a="$(count_at "$p_s1")"

    do_backup "$p_s1" bv1.rnbk
    if [ "$BACKUP_CODE" = "200" ]; then
      # 备份点 maxTxid 提取（实现已核对：JSON = {"dataset","file","maxTxid"}；
      # 余键防御——实现字段若调整仍可提取，miss 即 FAIL 暴露）
      txid_1="$(json_pick "$BACKUP_BODY" '.maxTxid' '.txid' '.max_txid' '.committedTxid' '.committed_txid' || true)"
      if [ -n "$txid_1" ]; then
        pass "W1.1" "写循环进行中在线备份成功（HTTP 200；备份点 maxTxid=$txid_1，body=$BACKUP_BODY）"
      else
        fail "W1.1" "备份 200 但响应 JSON 缺备份点 maxTxid（按实现核对 json_pick 键）：body=$(head -c 300 <<<"$BACKUP_BODY")"
      fi
    else
      fail "W1.1" "在线备份失败（HTTP $BACKUP_CODE）：$(head -c 300 <<<"$BACKUP_BODY")"
    fi

    # 备份后写入继续（显式写 + COUNT 增长）
    sleep 1
    if write_at "$p_s1" 9999 9999 afterbackup; then
      pass "W1.2" "备份后写入继续（显式 INSERT 204）"
    else
      fail "W1.2" "备份后显式 INSERT 失败"
    fi
    sleep 1
    count_b="$(count_at "$p_s1")"
    if [ -n "$count_a" ] && [ -n "$count_b" ] && [ "$count_b" -gt "$count_a" ] 2>/dev/null; then
      pass "W1.3" "COUNT 单调增（备份前 $count_a → 备份后 $count_b，服务全程可查）"
    else
      fail "W1.3" "COUNT 未增（前=${count_a:-?} 后=${count_b:-?}）"
    fi

    # 停写循环，记录终态（W2「时点性」对照）
    stop_writer
    sleep 1
    final_count="$(count_at "$p_s1")"
  else
    fail "W1.1" "单机容器 30s 未就绪"
    fail "W1.2" "前置失败跳过"
    fail "W1.3" "前置失败跳过"
    dump_diag "$C_SINGLE"
    finish_e2e; return
  fi

  # ================= W2 全量恢复（静止备份 → 新目录 → 新服 COUNT 精确对照） =================
  # 注：backup 响应 JSON 无 count 字段（已核对）——写循环中的备份点 COUNT 无精确来源；
  # W2 用「静止备份」（停写循环后备份点 = 终态精确已知）做等值断言（更强）。
  LAST_STAGE="W2"
  echo "== W2 全量恢复（静止备份 → restore --dir /data2 → 起新服 → COUNT = 备份点） =="
  local p_r2=""
  p_r2="$(pick_port "$P_R2" "$P_R2B")"
  local txid_f=""
  if [ -z "$p_r2" ] || [ -z "$final_count" ]; then
    fail "W2.1" "前置失败（终态未知或端口被占）跳过"
    fail "W2.2" "前置失败跳过"
    fail "W2.3" "前置失败跳过"
  else
    do_backup "$p_s1" bv-final.rnbk
    txid_f="$(json_pick "$BACKUP_BODY" '.maxTxid' || true)"
    if [ "$BACKUP_CODE" = "200" ] && [ -n "$txid_f" ]; then
      if do_restore "$V_BACKUPS" bv-final.rnbk "$V_REST2" /data2; then
        pass "W2.1" "rena restore 全量恢复成功（bv-final.rnbk〔静止备份点 maxTxid=$txid_f〕→ /data2，exit 0）"
      else
        fail "W2.1" "restore 失败（非零退出）"
      fi
    else
      fail "W2.1" "静止备份失败（HTTP $BACKUP_CODE）：$(head -c 300 <<<"$BACKUP_BODY")"
    fi
    docker run -d --name "$C_REST2" --label "rena.e2e.run=$RUN_ID" -p "$p_r2":3030 -v "$V_REST2":/data2 \
      "$IMAGE" serve --storage disk --dir /data2 --dataset-name "$DS" --port 3030 >/dev/null
    local rest2_count=""
    if wait_ready "$p_r2" 30; then
      rest2_count="$(count_at "$p_r2")"
      [ "$rest2_count" = "$final_count" ] \
        && pass "W2.2" "恢复库 COUNT = 备份点（$rest2_count == 静止终态 $final_count——精确等值）" \
        || fail "W2.2" "恢复 COUNT ≠ 备份点（restored=${rest2_count:-?} want=$final_count）"
    else
      fail "W2.2" "恢复实例 30s 未就绪"
      dump_diag "$C_REST2"
    fi
    # 恢复库活性（写读 roundtrip——恢复产物是标准单机目录可直接服务）
    if write_at "$p_r2" 7001 7002 restcheck; then
      local rest2_after=""
      rest2_after="$(count_at "$p_r2")"
      [ "$rest2_after" = "$(( ${final_count:-0} + 2 ))" ] \
        && pass "W2.3" "恢复库写读 roundtrip（INSERT 2 条 → COUNT=${rest2_after}）" \
        || fail "W2.3" "恢复库 roundtrip 计数异常（=${rest2_after:-?} want=$(( ${final_count:-0} + 2 ))）"
    else
      fail "W2.3" "恢复库写入失败"
    fi
  fi

  # ================= W3 PITR（--txid 路径 + 上界 fail-closed） =================
  # 语义（收口回改后）：备份不刷新 checkpoint 代 ⇒ 增量段 = [上次 checkpoint,
  # 备份点] 全部事务——restore bv2 --txid txid_1 回到备份 1 点状态（中间点）。
  LAST_STAGE="W3"
  echo "== W3 PITR（备份点后写 5 条 → 二备 → --txid 显式恢复点 + 超界拒绝） =="
  if [ -z "$final_count" ]; then
    fail "W3.1" "前置失败（终态未知）跳过"
    fail "W3.2" "前置失败跳过"
    fail "W3.3" "前置失败跳过"
    fail "W3.4" "前置失败跳过"
  else
    if write_at "$p_s1" 100 104 pitr; then
      count_after_5=$(( ${final_count:-0} + 5 ))
      pass "W3.1" "备份点后写入 5 条成功（终态 $final_count → $count_after_5）"
    else
      fail "W3.1" "备份点后写 5 条失败"
      count_after_5=""
    fi
    do_backup "$p_s1" bv2.rnbk
    local txid_2=""
    txid_2="$(json_pick "$BACKUP_BODY" '.maxTxid' || true)"
    if [ "$BACKUP_CODE" = "200" ] && [ -n "$txid_2" ]; then
      pass "W3.2" "第二次备份成功（含备份点后 5 条；HTTP 200，maxTxid=$txid_2）"
    else
      fail "W3.2" "第二次备份失败（HTTP $BACKUP_CODE）：$(head -c 300 <<<"$BACKUP_BODY")"
    fi

    local p_r3=""
    p_r3="$(pick_port "$P_R3" "$P_R3B")"
    if [ -z "$p_r3" ] || [ -z "$txid_2" ] || [ -z "$count_after_5" ]; then
      fail "W3.3" "前置失败（txid/端口缺失）跳过"
      fail "W3.4" "前置失败跳过"
    elif [ -n "$txid_1" ] && do_restore "$V_BACKUPS" bv2.rnbk "$V_REST3" /data3 --txid "$txid_1"; then
      pass "W3.3" "PITR 中间点 restore 成功（bv2.rnbk --txid $txid_1 = 备份 1 点 → /data3，exit 0）"
      docker run -d --name "$C_REST3" --label "rena.e2e.run=$RUN_ID" -p "$p_r3":3030 -v "$V_REST3":/data3 \
        "$IMAGE" serve --storage disk --dir /data3 --dataset-name "$DS" --port 3030 >/dev/null
      local pitr_count=""
      if wait_ready "$p_r3" 30; then
        pitr_count="$(count_at "$p_r3")"
        # 强对拍基准：bv1 全量恢复 = txid_1 时刻状态（与 bv2 --txid txid_1 同一
        # 时点——PITR 正确性 ≡ 两恢复路径状态等价；绝对 COUNT 无需预知〔写循环
        # 进行中备份点的精确条数不可静态断言〕）
        local ref_count="" p_ref=""
        p_ref="$(pick_port 3990 3991)"
        remove_owned_container "$C_REST3X" >/dev/null 2>&1 || true
        if [ -n "$p_ref" ] && do_restore "$V_BACKUPS" bv1.rnbk "$V_REST3X" /data3x; then
          docker run -d --name "$C_REST3X" --label "rena.e2e.run=$RUN_ID" -p "127.0.0.1:$p_ref:3030" \
            -v "$V_REST3X":/data3x "$IMAGE" serve --storage disk --dir /data3x \
            --dataset-name "$DS" --port 3030 >/dev/null
          if wait_ready "$p_ref" 30; then
            ref_count="$(count_at "$p_ref")"
          fi
        fi
        if [ -n "$ref_count" ] && [ "$pitr_count" = "$ref_count" ]; then
          pass "W3.4" "PITR 强对拍：bv2 --txid $txid_1 ≡ bv1 全量恢复（$pitr_count == $ref_count——两路径同为 txid_1 时刻状态，--txid 端到端生效）"
        else
          fail "W3.4" "PITR 对拍失败（pitr=${pitr_count:-?} ref=${ref_count:-?}〔bv1 全量=txid_1 状态〕）"
        fi
      else
        fail "W3.4" "PITR 恢复实例 30s 未就绪"
        dump_diag "$C_REST3"
      fi
    else
      fail "W3.3" "PITR restore 失败（非零退出）"
      fail "W3.4" "前置失败跳过"
    fi

    # 上界 fail-closed：T > max_txid → CLI 拒绝（退出非零；检查先于落盘零残留）
    if [ -n "$txid_2" ]; then
      local t_over=$(( txid_2 + 1000 ))
      if do_restore "$V_BACKUPS" bv2.rnbk "$V_REST3X" /data3x --txid "$t_over" 2>/dev/null; then
        fail "W3.5" "超界 --txid 未被拒（t=$t_over > maxTxid=$txid_2——fail-closed 缺失）"
      else
        pass "W3.5" "PITR 超界 fail-closed 拒绝（--txid $t_over > maxTxid $txid_2 → CLI 非零退出）"
      fi
    else
      fail "W3.5" "前置失败（txid_2 缺失）跳过"
    fi
  fi

  # ================= W4 集群→单机降级恢复 =================
  LAST_STAGE="W4"
  echo "== W4 集群→单机降级（3 节点写 → leader 备份 → 全集群 down → 单机恢复） =="
  # 复用 cluster-compose 服务拓扑；实际容器/卷/network 由 override 改为 RUN_ID 身份。
  local cl_p1="" cl_p2="" cl_p3=""
  if port_free "${CL_PORTS_MAIN[0]}" && port_free "${CL_PORTS_MAIN[1]}" && port_free "${CL_PORTS_MAIN[2]}"; then
    cl_p1=${CL_PORTS_MAIN[0]}; cl_p2=${CL_PORTS_MAIN[1]}; cl_p3=${CL_PORTS_MAIN[2]}
  elif port_free "${CL_PORTS_ALT[0]}" && port_free "${CL_PORTS_ALT[1]}" && port_free "${CL_PORTS_ALT[2]}"; then
    cl_p1=${CL_PORTS_ALT[0]}; cl_p2=${CL_PORTS_ALT[1]}; cl_p3=${CL_PORTS_ALT[2]}
    log "注意：${CL_PORTS_MAIN[*]} 被占，集群改用 ${CL_PORTS_ALT[*]}"
  fi
  if [ -z "$cl_p1" ]; then
    fail "W4.1" "集群端口组（${CL_PORTS_MAIN[*]} / ${CL_PORTS_ALT[*]}）均被占"
    fail "W4.2" "前置失败跳过"
    fail "W4.3" "前置失败跳过"
    fail "W4.4" "前置失败跳过"
  else
    # external 备份卷（down -v 不删——灾难模拟后备份文件存活）+ override（command 全量重写追加
    # --backup-dir /backups；command 是替换语义须全量抄 cluster-compose.yml，源文件变更须同步此处）
    ensure_owned_volume "$V_CLBACKUP" || return 1
    mkdir -p "$RUN_DIR"
    cat > "$OVERRIDE_FILE" <<EOF
# bv-backup-e2e 临时 override（用后删）；全部资源带 RUN_ID 所有权。
services:
  rena-n1:
    container_name: $C_N1
    labels: { rena.e2e.run: "$RUN_ID" }
    command: [serve, --storage, disk, --dir, /data, --dataset-name, default, --port, "3030", --cluster-init, "1,2,3", --cluster-node-id, "1", --cluster-peer, "2=http://rena-n2:3030", --cluster-peer, "3=http://rena-n3:3030", --cluster-secret, "rena-e2e-secret-$RUN_ID", --backup-dir, /backups]
    volumes: [rena-bu-n1-data:/data, rena-bv-cl-backups:/backups]
  rena-n2:
    container_name: $C_N2
    labels: { rena.e2e.run: "$RUN_ID" }
    command: [serve, --storage, disk, --dir, /data, --dataset-name, default, --port, "3030", --cluster-init, "1,2,3", --cluster-node-id, "2", --cluster-peer, "1=http://rena-n1:3030", --cluster-peer, "3=http://rena-n3:3030", --cluster-secret, "rena-e2e-secret-$RUN_ID", --backup-dir, /backups]
    volumes: [rena-bu-n2-data:/data, rena-bv-cl-backups:/backups]
  rena-n3:
    container_name: $C_N3
    labels: { rena.e2e.run: "$RUN_ID" }
    command: [serve, --storage, disk, --dir, /data, --dataset-name, default, --port, "3030", --cluster-init, "1,2,3", --cluster-node-id, "3", --cluster-peer, "1=http://rena-n1:3030", --cluster-peer, "2=http://rena-n2:3030", --cluster-secret, "rena-e2e-secret-$RUN_ID", --backup-dir, /backups]
    volumes: [rena-bu-n3-data:/data, rena-bv-cl-backups:/backups]
volumes:
  rena-bu-n1-data:
    name: $V_N1
    labels: { rena.e2e.run: "$RUN_ID" }
  rena-bu-n2-data:
    name: $V_N2
    labels: { rena.e2e.run: "$RUN_ID" }
  rena-bu-n3-data:
    name: $V_N3
    labels: { rena.e2e.run: "$RUN_ID" }
  rena-bv-cl-backups:
    external: true
    name: $V_CLBACKUP
networks:
  default:
    name: $N_CLUSTER
    labels: { rena.e2e.run: "$RUN_ID" }
EOF
    write_compose_owner
    export RENA_BU_PORT_N1=$cl_p1 RENA_BU_PORT_N2=$cl_p2 RENA_BU_PORT_N3=$cl_p3
    bv_compose up -d --remove-orphans >/dev/null

    local leader_port=""
    leader_port="$(wait_leader_port 60 "$cl_p1" "$cl_p2" "$cl_p3" || true)"
    if [ -n "$leader_port" ]; then
      local cl_n=60
      if write_at "$leader_port" 1 "$cl_n" cl; then
        local n_ok=1 p
        for p in "$cl_p1" "$cl_p2" "$cl_p3"; do
          wait_count_at "$p" "$cl_n" 30 || n_ok=0
        done
        [ $n_ok -eq 1 ] \
          && pass "W4.1" "集群三节点写复制追平（leader :$leader_port 写 $cl_n 条，COUNT 一致）" \
          || fail "W4.1" "三节点 COUNT 追平失败（want=$cl_n）"
      else
        fail "W4.1" "leader 写入失败"
      fi
    else
      fail "W4.1" "60s 内无 leader"
    fi

    if [ -n "$leader_port" ]; then
      # follower 备份被拒（leader only——快照与 raft.log 尾在 leader 最新；ADR-BV5）
      local fport=""
      local p
      for p in "$cl_p1" "$cl_p2" "$cl_p3"; do
        if [ "$p" != "$leader_port" ]; then fport="$p"; break; fi
      done
      do_backup "$fport" bv-cl-follower.rnbk
      if [ "$BACKUP_CODE" = 409 ] \
         && echo "$BACKUP_BODY" | grep -q 'NotLeader' \
         && echo "$BACKUP_BODY" | grep -Eq 'hint: n[1-9]'; then
        pass "W4.2" "follower 备份精确拒绝（HTTP 409 + NotLeader + leader hint）"
      else
        fail "W4.2" "follower 备份拒绝契约不符（want=409+NotLeader+hint；got=$BACKUP_CODE）：$(head -c 300 <<<"$BACKUP_BODY")"
      fi

      # leader 备份
      do_backup "$leader_port" bv-cl.rnbk
      [ "$BACKUP_CODE" = "200" ] \
        && pass "W4.3" "leader 备份成功（bv-cl.rnbk，HTTP 200）" \
        || fail "W4.3" "leader 备份失败（HTTP $BACKUP_CODE）：$(head -c 300 <<<"$BACKUP_BODY")"

      # 灾难模拟：全集群下线（external 备份卷存活）→ 单机恢复
      compose down -v --remove-orphans >/dev/null 2>&1 || true
      local p_clr=""
      p_clr="$(pick_port "$P_CLREST" "$P_CLRESTB")"
      if [ -z "$p_clr" ]; then
        fail "W4.4" "恢复端口 $P_CLREST/$P_CLRESTB 均被占"
      elif do_restore "$V_CLBACKUP" bv-cl.rnbk "$V_CLREST" /data4; then
        docker run -d --name "$C_CLREST" --label "rena.e2e.run=$RUN_ID" -p "$p_clr":3030 -v "$V_CLREST":/data4 \
          "$IMAGE" serve --storage disk --dir /data4 --dataset-name "$DS" --port 3030 >/dev/null
        if wait_ready "$p_clr" 30; then
          local clr_count=""
          clr_count="$(count_at "$p_clr")"
          [ "$clr_count" = "$cl_n" ] \
            && pass "W4.4" "集群→单机降级恢复（全集群 down → 单机 restore+serve → COUNT=$clr_count 一致）" \
            || fail "W4.4" "恢复 COUNT 不一致（=${clr_count:-?} want=$cl_n）"
        else
          fail "W4.4" "恢复实例 30s 未就绪"
          dump_diag "$C_CLREST"
        fi
      else
        fail "W4.4" "单机 restore 失败（非零退出）"
      fi
    else
      fail "W4.2" "前置失败（无 leader）跳过"
      fail "W4.3" "前置失败跳过"
      fail "W4.4" "前置失败跳过"
    fi
    rm -f "$OVERRIDE_FILE" >/dev/null 2>&1 || true
  fi

  finish_e2e
}

case "${1:-}" in
  e2e) cmd_e2e ;;
  down) cmd_down ;;
  *)
    echo "用法: $0 e2e|down"
    echo "  e2e  W1~W4 备份恢复验收断言全跑（镜像须含批 BV 代码）"
    echo "  down 清理全部容器/卷（rena-bv-* + 集群 rena-bu-*）"
    exit 1 ;;
esac
