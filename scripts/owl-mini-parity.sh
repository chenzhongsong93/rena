#!/usr/bin/env bash
# 批 U2 T3（ADR-U2-2，Debt #17②）：Jena OWL Mini 推理闭包差分探针容器管理。
# 用法：owl-mini-parity.sh up | down | status
# 容器：probe-owl-mini（fuseki:6.1.0，端口 3042->3030）
# 装配：assembler ja:InfModel + ja:reasonerURL OWLMiniFBRuleReasoner（批 U §2.2 三坑：
#   ①--entrypoint java 直起 -jar；②MSYS_NO_PATHCONV=1 + 容器内单斜杠路径；
#   ③reasonerURL 无 Factory 后缀）。语料 target/owl-mini-parity/data.ttl 单侧真源
#   （rena 侧 compute_closure 与 Jena 侧 InfModel 挂同一文件）。
set -euo pipefail

NAME=probe-owl-mini
PORT=3042
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="$ROOT/crates/rena-fuseki/tests/corpus/owl-mini"
IMG=fuseki:6.1.0

case "${1:-}" in
  up)
    mkdir -p "$DIR"
    # config.ttl / data.ttl 由本仓生成器落盘（见下）；若缺失即红步暴露
    for f in config.ttl data.ttl; do
      [ -f "$DIR/$f" ] || { echo "缺 $DIR/$f——版本控制语料须随仓（tests/corpus/owl-mini/）"; exit 1; }
    done
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    MSYS_NO_PATHCONV=1 docker run -d --name "$NAME" -p "$PORT":3030 \
      -v "$(cd "$DIR" && pwd -W 2>/dev/null || pwd):/jena-fuseki/probe" \
      --entrypoint java "$IMG" \
      -jar /jena-fuseki/fuseki-server.jar --config=/jena-fuseki/probe/config.ttl
    echo "等待 /ds 就绪..."
    for i in $(seq 1 30); do
      if NO_PROXY=127.0.0.1,localhost curl -sf "http://localhost:$PORT/\$/ping" >/dev/null 2>&1; then
        echo "probe-owl-mini 在线：http://localhost:$PORT/ds"
        exit 0
      fi
      sleep 1
    done
    echo "探针容器启动超时"; docker logs "$NAME" 2>&1 | tail -5; exit 1
    ;;
  down)
    docker rm -f "$NAME"
    ;;
  status)
    docker ps --filter "name=$NAME" --format "{{.Names}} {{.Status}} {{.Ports}}"
    ;;
  *)
    echo "用法: $0 up|down|status"; exit 1;;
esac
