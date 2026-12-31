#!/usr/bin/env bash
# rena HTTP 面冒烟（批 H T7 出口标准）：四端点（query/update/data/shacl）+ /$/metrics + /$/health。
# 批 I T5 扩展（E2E-022 完成面）：⑥ /$/ping 别名 + /$/server；
# 批 I T6 落地：⑦ /ui 四面板锚点 + 资产零 404 探针已启用（见文末组）。
# 用法：rena serve 已起（默认 127.0.0.1:3030，dataset 名 default）：
#   bash scripts/smoke-http.sh [base_url] [dataset]
# CI ubuntu / 本地 Git Bash 通用（入库形态选 .sh 而非 .ps1：仓内 scripts/ 全为跨平台
# 形态 + CI ubuntu runner，bash 双端通吃；Windows 本地经 Git Bash 运行）。
# 断言状态码与关键字段，任一失败 exit 1。
#
# !!! 破坏性警告（双审查 M-3/M-4 + 质量 M-1）!!!
#   步骤③ PUT ?default 是【整体替换】语义——目标 dataset 默认图被夹具 turtle 全覆盖；
#   随后 DELETE ?default【清空默认图】。步骤②/④ 的 INSERT DATA 夹具三元组
#   （ex.org/smoke-* 与 ex.org/smoke1）执行后【残留】在默认图中，脚本不做清理。
#   请只对【专用实例 / 专用 dataset】运行本脚本；serve 以 --storage disk 启动时
#   上述写入会落到持久化数据，切勿指向存有真实数据的实例。
set -euo pipefail

BASE="${1:-http://127.0.0.1:3030}"
DS="${2:-default}"
BODY="$(mktemp)"
trap 'rm -f "$BODY"' EXIT

PASS=0
fail() { echo "✗ $*" >&2; exit 1; }
ok()   { PASS=$((PASS + 1)); echo "✓ $*"; }

# req <method> <expect_code> <url> [curl 额外参数...]
# 响应体落 $BODY 供后续 grep；状态码不符即 fail。
# --max-time 10 统一兜底（质量 M-2）：对端挂起/半开连接时冒烟 10s 内失败退出，
# 不无限等待阻塞 CI/本地终端。
req() {
  local method="$1" expect="$2" url="$3"; shift 3
  local code
  code="$(curl -sS --max-time 10 -o "$BODY" -w '%{http_code}' -X "$method" "$@" "$url")" \
    || fail "curl 失败：$method $url"
  [ "$code" = "$expect" ] || fail "$method $url 期望 $expect 实际 $code：$(cat "$BODY")"
}

echo "smoke target: $BASE (dataset=$DS)"

# ①query：POST application/sparql-query 裸体 SELECT → 200 + head.vars
req POST 200 "$BASE/dataset/$DS/query" \
  -H 'Content-Type: application/sparql-query' \
  --data-raw 'SELECT * WHERE { ?s ?p ?o } LIMIT 5'
grep -q '"vars"' "$BODY" || fail "query 响应缺 head.vars：$(cat "$BODY")"
ok "query SELECT 200 + head.vars"

# ②update：POST application/sparql-update INSERT DATA → 204；再 query 验证写后读
req POST 204 "$BASE/dataset/$DS/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-raw 'INSERT DATA { <http://ex.org/smoke-s> <http://ex.org/smoke-p> "smoke" }'
req POST 200 "$BASE/dataset/$DS/query" \
  -H 'Content-Type: application/sparql-query' \
  --data-raw 'ASK { <http://ex.org/smoke-s> <http://ex.org/smoke-p> "smoke" }'
grep -q '"boolean"[[:space:]]*:[[:space:]]*true' "$BODY" \
  || fail "update 写后读 ASK 非 true：$(cat "$BODY")"
ok "update INSERT DATA 204 + 写后读 ASK=true"

# ③data（GSP）：PUT ?default text/turtle → 200（批 Z gap④ 成功码 Fuseki 对齐
# 后默认图恒 200——命名图新建 201/已存在 200；本步期望码随目标形态钉版）；
# GET ?default → 200 含三元组；DELETE → 204
req PUT 200 "$BASE/dataset/$DS/data?default" \
  -H 'Content-Type: text/turtle' \
  --data-raw '@prefix ex: <http://ex.org/> . ex:gsp1 ex:p "gsp-smoke" .'
req GET 200 "$BASE/dataset/$DS/data?default"
grep -q 'gsp1' "$BODY" || fail "GSP GET 未含写入三元组：$(cat "$BODY")"
req DELETE 204 "$BASE/dataset/$DS/data?default"
# DELETE 回验（质量 M-1）：再 GET 默认图，夹具三元组须已消失（反向 grep）
req GET 200 "$BASE/dataset/$DS/data?default"
if grep -q 'gsp1' "$BODY"; then
  fail "GSP DELETE 后默认图仍含夹具三元组：$(cat "$BODY")"
fi
ok "data PUT/GET/DELETE ?default 全动词链路 + DELETE 回验图已清空"

# ④shacl：先注入违例数据（ex:smoke1 a ex:Person，无 ex:name），
# 再 POST text/turtle shapes（minCount 1 违例夹具）→ 422 + head.conforms=false
req POST 204 "$BASE/dataset/$DS/update" \
  -H 'Content-Type: application/sparql-update' \
  --data-raw 'INSERT DATA { <http://ex.org/smoke1> a <http://ex.org/Person> }'
req POST 422 "$BASE/dataset/$DS/shacl" \
  -H 'Content-Type: text/turtle' \
  --data-raw '@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex.org/> .
ex:PersonShape a sh:NodeShape ;
  sh:targetClass ex:Person ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ] .'
grep -q '"conforms"[[:space:]]*:[[:space:]]*false' "$BODY" \
  || fail "shacl 违例报告 head.conforms 非 false：$(cat "$BODY")"
ok "shacl minCount 违例 422 + head.conforms=false"

# ⑤观测面：/$/metrics → 200 含带 label 的 rena_http_requests_total 样本行
# （质量 M-1：裸名字 grep 会被 HELP/TYPE 注释行假绿满足，须匹配
#  `rena_http_requests_total{endpoint=` 形态的真实样本行）；/$/health → 200 status ok
req GET 200 "$BASE/\$/metrics"
grep -q 'rena_http_requests_total{endpoint=' "$BODY" \
  || fail "metrics 缺 rena_http_requests_total 样本行：$(head -c 400 "$BODY")"
req GET 200 "$BASE/\$/health"
grep -q '"status"[[:space:]]*:[[:space:]]*"ok"' "$BODY" \
  || fail "health 响应非 ok：$(cat "$BODY")"
ok "/\$/metrics 可刮 + /\$/health ok"

# ⑥观测面扩展（批 I T5，E2E-022 完成面）：/$/ping（批 I T2 ADR-I4 别名）200 + status ok；
# /$/server 200 + name/datasets 字段（测试设计§4.3 E2E-022 服务信息流三端点之一——
# 计划 G-7 按「⑤ 已含 server」立项，实读 ⑤ 仅覆盖 metrics/health，此处补齐）
req GET 200 "$BASE/\$/ping"
grep -q '"status"[[:space:]]*:[[:space:]]*"ok"' "$BODY" \
  || fail "ping 响应非 ok：$(cat "$BODY")"
ok "/\$/ping 别名 200 + status ok"
req GET 200 "$BASE/\$/server"
grep -q '"name"[[:space:]]*:[[:space:]]*"rena-fuseki"' "$BODY" \
  || fail "server 响应缺 name=rena-fuseki：$(cat "$BODY")"
grep -q '"datasets"' "$BODY" || fail "server 响应缺 datasets 字段：$(cat "$BODY")"
ok "/\$/server 200 + name/datasets"

# ⑦ /ui 验收台（批 I T6 ADR-I2）：200 text/html + 四面板锚点 + 关键资产零 404
# 【批 I T6 已落地，本组探针启用——计划 Task5 Step2.2 钉死原文逐字保留】
req GET 200 "$BASE/ui"
for anchor in 'id="panel-query"' 'id="panel-explore"' 'id="panel-shacl"' 'id="panel-health"'; do
  grep -q "$anchor" "$BODY" || fail "/ui 缺面板锚点 $anchor"
done
for asset in /ui/assets/app.js /ui/assets/style.css /ui/assets/vendor/vis-network.min.js; do
  req GET 200 "$BASE$asset"
done
ok "/ui 四面板锚点 + 3 资产 200"

echo "smoke OK（$PASS 组断言全过，target=$BASE）"
