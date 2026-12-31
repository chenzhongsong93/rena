#!/usr/bin/env bash
# doc-smoke: graphrag-pattern.md —— 教程可执行性实测（批 CD 分片 g2）。
# 端口段【3121】；二进制 target/release/rena.exe；不起 docker。
# 断言 = docs/user-guide/howto/graphrag-pattern.md「逐步实操」每个「→ 结果」
# +「验证（精确断言式）」1~5 全条。
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="$ROOT/target/release/rena.exe"
SLUG="graphrag-pattern"
PORT=3121
WORK="$ROOT/target/doc-smoke/$SLUG"
DATA="$WORK/data"
LOG="$WORK/server.log"
OWNER="$WORK/rena-$PORT.owner"
PASS=0; TOTAL=0

[ -x "$BIN" ] || { echo "FAIL: 无 release 二进制（$BIN）"; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "FAIL: 需要 jq"; exit 1; }

http() { NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost curl -s "$@"; }

port_pid() { # 端口反查原生 PID（TCP LISTENING 行——列匹配防 :31210 误中）
  netstat -ano | LC_ALL=C awk -v p=":$PORT" 'toupper($1)=="TCP" && $4=="LISTENING" \
    && ($2 ~ p"$") {print $5; exit}' | tr -d '\r'
}

stop_owned() { # owner 文件唯一凭据：kill → 等 → netstat 复查 → taskkill //F 兜底
  local pid=""
  [ -f "$OWNER" ] || return 0
  pid="$(sed -n 's/^pid=//p' "$OWNER" | head -1)"
  rm -f "$OWNER"
  [ -n "$pid" ] || return 0
  kill "$pid" 2>/dev/null || true
  local i
  for ((i=0; i<3; i++)); do [ -z "$(port_pid)" ] && return 0; sleep 1; done
  echo "[cleanup] kill 后端口 $PORT 仍 LISTENING，taskkill //F 兜底（pid=$pid）"
  taskkill //F //PID "$pid" >/dev/null 2>&1 || true
  for ((i=0; i<10; i++)); do [ -z "$(port_pid)" ] && return 0; sleep 1; done
  echo "[cleanup] FAIL：端口 $PORT 仍被占用"
  return 1
}

exit_cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  stop_owned || rc=1
  if [ -n "$(port_pid)" ]; then echo "SMOKE $SLUG FAIL (port $PORT 未释放)"; rc=1; fi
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

# ---- 起服务：nohup 三重脱离 + 端口反查原生 PID 记 owner ----
rm -rf "$WORK"; mkdir -p "$DATA"
( cd "$ROOT" || exit 1
  NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
    nohup "$BIN" serve --storage disk --dir "$DATA" --dataset-name default \
      --port "$PORT" >"$LOG" 2>&1 </dev/null &
) >/dev/null 2>&1 </dev/null
pid=""
for i in $(seq 1 30); do pid="$(port_pid)"; [ -n "$pid" ] && break; sleep 1; done
[ -n "$pid" ] || { echo "FAIL: 服务未起（netstat 无 :$PORT）"; tail -20 "$LOG" 2>/dev/null || true; exit 1; }
printf 'type=rena\npid=%s\n' "$pid" > "$OWNER"
for i in $(seq 1 30); do
  http -o /dev/null "http://127.0.0.1:$PORT/\$/ping" 2>/dev/null && break; sleep 1
done

BASE="http://127.0.0.1:$PORT/dataset/default"

# ---- 第 0 步：ping + 装载示例图（含 rena:embedding 向量锚点） ----
check "0.1 /\$/ping" '{"status":"ok"}' "$(http "http://127.0.0.1:$PORT/\$/ping")"

code="$(http -o /dev/null -w '%{http_code}' -X POST "$BASE/data?default" \
  -H 'Content-Type: text/turtle' \
  --data-binary 'PREFIX ex: <http://example/kg#>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
PREFIX renav: <https://rena.dev/ns#>
ex:alice ex:knows ex:bob, ex:carol .
ex:bob   ex:knows ex:dave .
ex:carol ex:knows ex:dave .
ex:dave  ex:knows ex:eve .
ex:alice rdfs:label "Alice" .
ex:bob   rdfs:label "Bob" .
ex:carol rdfs:label "Carol" .
ex:dave  rdfs:label "Dave" .
ex:eve   rdfs:label "Eve" .
ex:alice renav:embedding "0.9,0.2" .
ex:bob   renav:embedding "0.8,0.3" .
ex:carol renav:embedding "0.1,0.9" .
ex:dave  renav:embedding "0.7,0.4" .
ex:eve   renav:embedding "0.2,0.8" .')"
check "0.2 GSP 装载默认图" "200" "$code"

q() { http -X POST "$BASE/query" -H 'Content-Type: application/sparql-query' \
        --data-binary "$1"; }

# ---- 第 1 步：rena:knn 精确 top-k（验证 1：3 行 + alice 首位 0.000000 + 严格升序） ----
kn3="$(q 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?node ?rena_score WHERE { ?node rena:knn "0.9,0.2|3" }')"
n3="$(echo "$kn3" | jq -r '.results.bindings | length')"
check "1.1 knn 恰 3 行" "3" "$n3"
r1n="$(echo "$kn3" | jq -r '.results.bindings[0].node.value')"
r1s="$(echo "$kn3" | jq -r '.results.bindings[0].rena_score.value')"
check "1.2 首行 node=ex:alice" "http://example/kg#alice" "$r1n"
check "1.3 首行 score=0.000000" "0.000000" "$r1s"
r2n="$(echo "$kn3" | jq -r '.results.bindings[1].node.value')"; r2s="$(echo "$kn3" | jq -r '.results.bindings[1].rena_score.value')"
r3n="$(echo "$kn3" | jq -r '.results.bindings[2].node.value')"; r3s="$(echo "$kn3" | jq -r '.results.bindings[2].rena_score.value')"
check "1.4 序 = alice/bob/dave（手算 0/0.141421/0.282843）" \
  "http://example/kg#alice 0.000000|http://example/kg#bob 0.141421|http://example/kg#dave 0.282843" \
  "$r1n $r1s|$r2n $r2s|$r3n $r3s"
TOTAL=$((TOTAL+1))
if echo "$kn3" | jq -e '(.results.bindings | map(.rena_score.value | tonumber)) as $s | $s[0] < $s[1] and $s[1] < $s[2]' >/dev/null 2>&1; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  1.5 三行距离严格递增"
else
  echo "  [$TOTAL] FAIL  1.5 距离非严格递增（$r1s/$r2s/$r3s）"
fi

# ---- 第 1 步（近似档）：rena:knn_ann 同题同序 ----
ka3="$(q 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?node ?rena_score WHERE { ?node rena:knn_ann "0.9,0.2|3|300" }')"
check "1.6 knn_ann 同序 3 行（HNSW 召回 1.0）" \
  "$(echo "$kn3" | jq -c '[.results.bindings[] | [.node.value, .rena_score.value]]')" \
  "$(echo "$ka3" | jq -c '[.results.bindings[] | [.node.value, .rena_score.value]]')"

# ---- 第 1 步（join）：knn 结果与常规模式 join ----
kj="$(q 'PREFIX rena: <https://rena.dev/fn#>
PREFIX ex: <http://example/kg#>
SELECT ?node WHERE { ?node rena:knn "0.9,0.2|3" . ?node ex:knows ?mid } GROUP BY ?node')"
check "1.7 knn join knows——3 个命中全有出边" "3" "$(echo "$kj" | jq -r '.results.bindings | length')"

# ---- 第 2 步：rena:ppr（验证 2：alice 居首 + Σ≈1 ±0.001） ----
ppr="$(q 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?node ?rena_score WHERE {
  ?node rena:ppr "http://example/kg#alice|0.5|http://example/kg#knows" }')"
p1="$(echo "$ppr" | jq -r '.results.bindings[0].node.value')"
pn="$(echo "$ppr" | jq -r '.results.bindings | length')"
check "2.1 ppr 首位 = ex:alice（种子居首）" "http://example/kg#alice" "$p1"
check "2.2 ppr 非零分节点 = 5（全连通）" "5" "$pn"
plast="$(echo "$ppr" | jq -r '.results.bindings[4].node.value')"
check "2.3 ppr 末位 = ex:eve" "http://example/kg#eve" "$plast"
sum="$(echo "$ppr" | jq -r '[.results.bindings[].rena_score.value | tonumber] | add')"
TOTAL=$((TOTAL+1))
if echo "$ppr" | jq -e '([.results.bindings[].rena_score.value | tonumber] | add - 1 | if . < 0 then -. else . end) < 0.001' >/dev/null 2>&1; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  2.4 归一化 Σ≈1（实得 $sum）"
else
  echo "  [$TOTAL] FAIL  2.4 Σ≠1 ±0.001（实得 $sum）"
fi
p2="$(echo "$ppr" | jq -r '.results.bindings[1].rena_score.value')"
p3="$(echo "$ppr" | jq -r '.results.bindings[2].rena_score.value')"
TOTAL=$((TOTAL+1))
if echo "$ppr" | jq -e '(.results.bindings[1].rena_score.value | tonumber) == (.results.bindings[2].rena_score.value | tonumber)' >/dev/null 2>&1; then
  PASS=$((PASS+1)); echo "  [$TOTAL] PASS  2.5 bob/carol 结构对称同分"
else
  echo "  [$TOTAL] FAIL  2.5 bob/carol 分歧（$p2 vs $p3）"
fi

# ---- 第 3 步（候选未写时）：bestCandidate 零行（fail-closed 面） ----
bc0="$(q 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?obj ?rena_score WHERE {
  ?obj rena:bestCandidate "http://example/kg#dave|http://example/kg#affiliation" }')"
check "3.1 未写候选时 bestCandidate 零行" "0" "$(echo "$bc0" | jq -r '.results.bindings | length')"

# ---- 第 4 步：多候选写入（RDF 1.2 annotation）→ 204 ----
code="$(http -o /dev/null -w '%{http_code}' -X POST "$BASE/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example/kg#>
PREFIX oag: <https://rena.dev/oag#>
INSERT DATA {
  ex:dave ex:affiliation ex:InstA {| oag:confidence 0.7 |} .
  ex:dave ex:affiliation ex:InstB {| oag:confidence 0.9 |} .
}')"
check "4.1 多候选写入 204" "204" "$code"

# ---- 第 3 步（复跑）：恰 1 行 (ex:InstB, 0.900000)（验证 3） ----
bc="$(q 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?obj ?rena_score WHERE {
  ?obj rena:bestCandidate "http://example/kg#dave|http://example/kg#affiliation" }')"
check "3.2 bestCandidate 恰 1 行" "1" "$(echo "$bc" | jq -r '.results.bindings | length')"
check "3.3 最高置信候选 = ex:InstB / 0.900000" \
  "http://example/kg#InstB 0.900000" \
  "$(echo "$bc" | jq -r '.results.bindings[0].obj.value + " " + .results.bindings[0].rena_score.value')"

# ---- 第 4 步：冲突检测模板——同 (s,p) 2 候选 ----
cf="$(q 'PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX oag: <https://rena.dev/oag#>
SELECT ?s ?p (COUNT(?o) AS ?n) WHERE {
  ?r rdf:reifies <<( ?s ?p ?o )>> ; oag:confidence ?c .
} GROUP BY ?s ?p HAVING(COUNT(?o) > 1)')"
check "4.2 冲突检测模板命中 1 组 (dave, affiliation, n=2)" \
  "http://example/kg#dave|http://example/kg#affiliation|2" \
  "$(echo "$cf" | jq -r '.results.bindings[0] | .s.value + "|" + .p.value + "|" + .n.value')"

# ---- 验证 4：fail-closed 零行三例 ----
fc1="$(q 'PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE { ?node rena:knn "abc|1" }')"
check "5.1 knn 坏向量词法 → 零行" "0" "$(echo "$fc1" | jq -r '.results.bindings | length')"
fc2="$(q 'PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE { ?node rena:ppr "urn:x|0" }')"
check "5.2 ppr damping 越界 → 零行" "0" "$(echo "$fc2" | jq -r '.results.bindings | length')"
fc3="$(q 'PREFIX rena: <https://rena.dev/fn#> SELECT ?obj ?rena_score WHERE { ?obj rena:bestCandidate "http://example/kg#eve|http://example/kg#age" }')"
check "5.3 bestCandidate 无注解候选 → 零行" "0" "$(echo "$fc3" | jq -r '.results.bindings | length')"

# ---- 验证 5：维度不齐跳过 ----
code="$(http -o /dev/null -w '%{http_code}' -X POST "$BASE/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'PREFIX ex: <http://example/kg#>
PREFIX renav: <https://rena.dev/ns#>
INSERT DATA { ex:ghost renav:embedding "1.0,2.0,3.0" . }')"
check "6.1 ghost 三维向量写入 204" "204" "$code"
g10="$(q 'PREFIX rena: <https://rena.dev/fn#>
SELECT ?node WHERE { ?node rena:knn "0.9,0.2|10" }')"
check "6.2 ghost 被跳过（零行命中）" "0" \
  "$(echo "$g10" | jq -r '[.results.bindings[].node.value | select(. == "http://example/kg#ghost")] | length')"
check "6.3 其余 5 节点仍在结果集" "5" "$(echo "$g10" | jq -r '.results.bindings | length')"

echo
if [ $PASS -eq $TOTAL ]; then
  echo "SMOKE $SLUG PASS ($PASS/$TOTAL)"
else
  echo "SMOKE $SLUG FAIL ($PASS/$TOTAL)"
fi
[ $PASS -eq $TOTAL ]
