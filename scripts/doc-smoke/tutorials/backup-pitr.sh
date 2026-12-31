#!/usr/bin/env bash
# doc-smoke: backup-pitr.md —— 教程可执行性实测（批 CD 分片 g2）。
# 端口段【3125/3126/3127】；二进制 target/release/rena.exe；不起 docker。
# 断言 = backup-pitr.md「逐步实操」每个「→ 结果」+「验证」1~5 全条
#（单机主链；集群 leader-only 409 段为可选——已在 cluster-ha.sh 6.4 覆盖）。
# 已知边界不写断言：跨 checkpoint 窗的更早时点回拨不受契约保障（本脚本两次
# 备份紧邻执行 = 同窗形态，即教程与 bv e2e W3 锁定的形态）。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG="backup-pitr"
PSRC=3125; PREST=3126; PPITR=3127
WORK="$ROOT/target/doc-smoke/$SLUG"
BACKUPS="$WORK/backups"
PASS=0; TOTAL=0

[ -x "$BIN" ] || { echo "FAIL: 无 release 二进制（$BIN）"; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "FAIL: 需要 jq"; exit 1; }

http() { NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost curl -s "$@"; }

port_pid() { local port=$1
  netstat -ano | LC_ALL=C awk -v p=":$port" 'toupper($1)=="TCP" && $4=="LISTENING" \
    && ($2 ~ p"$") {print $5; exit}' | tr -d '\r'
}
owner_of() { echo "$WORK/rena-$1.owner"; }

stop_owned() { # port——owner 文件唯一凭据；kill → netstat 复查 → taskkill //F 兜底
  local port=$1 pid="" f i
  f="$(owner_of "$port")"
  [ -f "$f" ] || return 0
  pid="$(sed -n 's/^pid=//p' "$f" | head -1)"
  rm -f "$f"
  [ -n "$pid" ] || return 0
  kill "$pid" 2>/dev/null || true
  for ((i=0; i<3; i++)); do [ -z "$(port_pid "$port")" ] && return 0; sleep 1; done
  taskkill //F //PID "$pid" >/dev/null 2>&1 || true
  for ((i=0; i<10; i++)); do [ -z "$(port_pid "$port")" ] && return 0; sleep 1; done
  echo "[cleanup] FAIL：端口 $port 仍被占用"; return 1
}

exit_cleanup() {
  local rc=$? port
  trap - EXIT INT TERM
  for port in $PSRC $PREST $PPITR; do stop_owned "$port" || rc=1; done
  for port in $PSRC $PREST $PPITR; do
    if [ -n "$(port_pid "$port")" ]; then echo "SMOKE $SLUG FAIL (port $port 未释放)"; rc=1; fi
  done
  exit "$rc"
}
trap exit_cleanup EXIT
trap 'exit 130' INT TERM

check() { # desc expected actual
  TOTAL=$((TOTAL+1))
  if [ "$2" = "$3" ]; then
    PASS=$((PASS+1)); echo "  [$TOTAL] PASS  $1"
  else
    echo "  [$TOTAL] FAIL  $1（期望 '$2'，实际 '${3:0:300}'）"
  fi
}
check_contains() { # desc expected_substring actual
  TOTAL=$((TOTAL+1))
  if printf '%s' "$3" | grep -qF -- "$2"; then
    PASS=$((PASS+1)); echo "  [$TOTAL] PASS  $1"
  else
    echo "  [$TOTAL] FAIL  $1（期望含 '$2'，实际 '${3:0:300}'）"
  fi
}

start_rena() { # port datadir [extra serve args...]
  local port=$1 dir=$2; shift 2
  ( cd "$ROOT" || exit 1
    NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
      nohup "$BIN" serve --storage disk --dir "$dir" --dataset-name default \
        --port "$port" "$@" >"$WORK/server-$port.log" 2>&1 </dev/null &
  ) >/dev/null 2>&1 </dev/null
  local pid="" i
  for ((i=0; i<30; i++)); do pid="$(port_pid "$port")"; [ -n "$pid" ] && break; sleep 1; done
  [ -n "$pid" ] || { echo "FAIL: :$port 未起"; tail -15 "$WORK/server-$port.log" 2>/dev/null || true; return 1; }
  printf 'type=rena\npid=%s\n' "$pid" > "$(owner_of "$port")"
  for ((i=0; i<30; i++)); do
    http -o /dev/null "http://127.0.0.1:$port/\$/ping" 2>/dev/null && return 0
    sleep 1
  done
  echo "FAIL: :$port ping 超时"; return 1
}

count_at() {
  http -X POST "http://127.0.0.1:$1/dataset/default/query" \
    -H 'Content-Type: application/sparql-query' \
    --data-binary 'SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }' 2>/dev/null \
    | jq -r '.results.bindings[0].c.value // empty' 2>/dev/null || true
}
insert_at() { # port payload → HTTP code
  http -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:$1/dataset/default/update" \
    -H 'Content-Type: application/sparql-update' --data-binary "$2" 2>/dev/null
}
do_backup() { # port filename——结果入全局 BACKUP_CODE/BACKUP_BODY（直接调用勿套 $()）
  local bf; bf="$(mktemp)"
  BACKUP_CODE="$(http -o "$bf" -w '%{http_code}' -X POST \
    "http://127.0.0.1:$1/\$/datasets/default/backup?to=$2" 2>/dev/null)" || BACKUP_CODE="ERR"
  BACKUP_BODY="$(cat "$bf" 2>/dev/null || true)"
  rm -f "$bf"
}

# ---- 第 1 步：起带 --backup-dir 的实例 ----
rm -rf "$WORK"; mkdir -p "$BACKUPS"
start_rena "$PSRC" "$WORK/src-data" --backup-dir "$BACKUPS"
check "1.1 /\$/ping" '{"status":"ok"}' "$(http "http://127.0.0.1:$PSRC/\$/ping")"

# ---- 第 2 步：播种 3 条 + 备份 1（拿 maxTxid 锚 1）----
code="$(insert_at "$PSRC" 'PREFIX e: <http://rena-howto/b#>
INSERT DATA { e:v1 e:p "one" . e:v2 e:p "two" . e:v3 e:p "three" . }')"
check "2.1 播种 3 条 204" "204" "$code"

do_backup "$PSRC" howto-1.rnbk
b1code="$BACKUP_CODE"
TXID1="$(echo "$BACKUP_BODY" | jq -r '.maxTxid // empty' 2>/dev/null || true)"
check "2.2 备份 1 → 200" "200" "$b1code"
check "2.3 备份 1 响应 JSON 恰含 dataset/file/maxTxid" \
  '["dataset","file","maxTxid"]' "$(echo "$BACKUP_BODY" | jq -c 'keys | sort')"
check "2.4 备份 1 响应 file 字段" "howto-1.rnbk" "$(echo "$BACKUP_BODY" | jq -r '.file')"
check "2.5 备份 1 maxTxid 为正整数" "yes" "$([ -n "$TXID1" ] && [ "$TXID1" -gt 0 ] 2>/dev/null && echo yes)"
check "2.6 备份文件落盘 .rnbk" "yes" "$([ -f "$BACKUPS/howto-1.rnbk" ] && echo yes)"

# ---- 第 3 步：备份点后写 2 条（不停服）+ 备份 2 ----
code="$(insert_at "$PSRC" 'PREFIX e: <http://rena-howto/b#>
INSERT DATA { e:v4 e:p "four" . e:v5 e:p "five" . }')"
check "3.1 备份间写入即时 204（不停服——验证 5）" "204" "$code"
check "3.2 备份后全库 COUNT=5" "5" "$(count_at "$PSRC")"

do_backup "$PSRC" howto-2.rnbk
b2code="$BACKUP_CODE"
TXID2="$(echo "$BACKUP_BODY" | jq -r '.maxTxid // empty' 2>/dev/null || true)"
check "3.3 备份 2 → 200" "200" "$b2code"
check "3.4 备份 2 响应 JSON 恰含 dataset/file/maxTxid" \
  '["dataset","file","maxTxid"]' "$(echo "$BACKUP_BODY" | jq -c 'keys | sort')"
TOTAL=$((TOTAL+1))
if [ -n "$TXID1" ] && [ -n "$TXID2" ] && [ "$TXID2" -gt "$TXID1" ] 2>/dev/null; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  3.5 maxTxid 严格递增（$TXID1 → $TXID2——验证 1）"
else
  echo "  [$TOTAL] FAIL  3.5 maxTxid 未递增（$TXID1 → $TXID2）"
fi

# ---- 第 4 步：全量恢复 → 起新服 → COUNT=5 + 写读 roundtrip（验证 2）----
ROUT="$("$BIN" restore --backup "$BACKUPS/howto-2.rnbk" --dir "$WORK/restore-full" 2>&1)" \
  && rcode=0 || rcode=$?
check "4.1 restore 全量退出码 0" "0" "$rcode"
check "4.2 restore 输出 restoredTxid = 备份 2 锚" "$TXID2" "$(echo "$ROUT" | head -1 | jq -r '.restoredTxid')"
check_contains "4.3 restore 尾行提示可直接 serve" "恢复完成" "$ROUT"
start_rena "$PREST" "$WORK/restore-full"
check "4.4 恢复实例 COUNT = 5（备份 2 点全量）" "5" "$(count_at "$PREST")"
code="$(insert_at "$PREST" 'PREFIX e: <http://rena-howto/b#> INSERT DATA { e:v6 e:p "six" . }')"
check "4.5 恢复库写读 roundtrip：INSERT 204" "204" "$code"
check "4.6 恢复库写后 COUNT = 6" "6" "$(count_at "$PREST")"

# ---- 第 5 步：PITR——备份 2 文件 + --txid 锚 1 → 备份 1 时点（验证 3）----
ROUT2="$("$BIN" restore --backup "$BACKUPS/howto-2.rnbk" --dir "$WORK/restore-pitr" --txid "$TXID1" 2>&1)" \
  && r2code=0 || r2code=$?
check "5.1 PITR restore 退出码 0" "0" "$r2code"
check "5.2 PITR restoredTxid = 锚 1（≤T 落 >T 丢）" "$TXID1" "$(echo "$ROUT2" | head -1 | jq -r '.restoredTxid')"
start_rena "$PPITR" "$WORK/restore-pitr"
check "5.3 PITR 实例 COUNT = 3（恰为备份 1 点状态，锚后 2 条丢弃）" "3" "$(count_at "$PPITR")"
TOTAL=$((TOTAL+1))
if http -X POST "http://127.0.0.1:$PPITR/dataset/default/query" \
     -H 'Content-Type: application/sparql-query' \
     --data-binary 'SELECT (COUNT(*) AS ?c) WHERE { ?s <http://rena-howto/b#p> ?o }' 2>/dev/null \
     | jq -e '.results.bindings[0].c.value == "3"' >/dev/null 2>&1; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  5.4 PITR 实例含锚前全部谓词三元组"
else
  echo "  [$TOTAL] FAIL  5.4 PITR 谓词计数异常"
fi

# ---- 第 6 步：超界 fail-closed（验证 4）----
OVER="$WORK/restore-overflow"
ROUT3="$("$BIN" restore --backup "$BACKUPS/howto-2.rnbk" --dir "$OVER" --txid $((TXID2 + 999)) 2>&1)" \
  && r3code=0 || r3code=$?
TOTAL=$((TOTAL+1))
if [ "$r3code" != "0" ]; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  6.1 超界 --txid CLI 非零退出（exit $r3code）"
else
  echo "  [$TOTAL] FAIL  6.1 超界 --txid 未被拒（exit 0）"
fi
check_contains "6.2 拒绝文案（超过备份点）" "超过备份点" "$ROUT3"
check "6.3 检查先于落盘——目标目录零残留（未创建）" "absent" "$([ ! -e "$OVER" ] && echo absent)"

# 可选段（单机主链不跑）：集群 follower 备份 409 NotLeader——cluster-ha.sh 6.4/6.5 已覆盖。

echo
if [ $PASS -eq $TOTAL ]; then
  echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"
else
  echo "SMOKE $SLUG FAIL ($PASS/$TOTAL)"
fi
[ $PASS -eq $TOTAL ]
