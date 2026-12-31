#!/usr/bin/env bash
# doc-smoke-run.sh — 批 CD：用户文档 doc-smoke 总入口（DOC-SMOKE-001~003）。
#
# 组成：
#   charts   图表再生成一致性（gen-perf-charts.py 重跑后零 diff）
#   links    链接校验（断链/外链域白名单）
#   cli      CLI 参考页与 rena --help 子命令清单逐字对拍
#   tutorial 逐篇教程脚本（scripts/doc-smoke/tutorials/*.sh 串行）
#
# 用法：bash scripts/doc-smoke/run.sh [charts|links|cli|tutorial|all]
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
STAGE="${1:-all}"
FAILED=0

step() { echo "[doc-smoke] $*"; }

do_charts() {
  step "charts: 再生成 + 一致性"
  python "$ROOT/scripts/gen-perf-charts.py" >/dev/null || { echo "FAIL: 图表生成器报错"; return 1; }
  if ! git -C "$ROOT" diff --quiet -- docs/user-guide/assets/; then
    echo "FAIL: 重生成图表与仓内版本不一致（数字改动未同步？）"; return 1
  fi
  echo "charts PASS"
}

do_links() {
  step "links: 链接校验"
  python "$ROOT/scripts/doc-smoke/links.py" || return 1
}

do_cli() {
  step "cli: 子命令对拍"
  local bin="${RENA_BIN:-${CARGO_TARGET_DIR:-$ROOT/target}/release/rena.exe}"
  [ -x "$bin" ] || bin="${CARGO_TARGET_DIR:-$ROOT/target}/release/rena"
  [ -x "$bin" ] || { echo "FAIL: release 二进制不存在（先 cargo build --release -p rena）"; return 1; }
  local doc="$ROOT/docs/user-guide/cli-reference.md"
  local sub want got
  for sub in serve load migrate restore help; do
    want=1; got=0
    grep -q "^| \`$sub\`" "$doc" && got=1
    "$bin" --help 2>/dev/null | grep -q "^  $sub " && : || want=0
    if [ "$want" = 1 ] && [ "$got" = 1 ]; then continue; fi
    if [ "$want" = 0 ] && [ "$got" = 0 ]; then continue; fi
    echo "FAIL: 子命令 $sub 文档/实际不一致（help 有=$want 文档有=$got）"; return 1
  done
  # 反向：文档不得含二进制没有的子命令行
  while IFS= read -r line; do
    local s; s="$(printf '%s' "$line" | sed -n 's/^| `\([a-z-]*\)` .*/\1/p')"
    [ -n "$s" ] || continue
    "$bin" --help 2>/dev/null | grep -q "^  $s " || { echo "FAIL: 文档含不存在的子命令 $s"; return 1; }
  done < <(grep '^| `' "$doc")
  echo "cli PASS"
}

do_tutorial() {
  step "tutorial: 逐篇教程脚本"
  local d="$ROOT/scripts/doc-smoke/tutorials" script rc pass=0 total=0
  [ -d "$d" ] || { echo "（尚无教程脚本目录）tutorial PASS (0/0)"; return 0; }
  for script in "$d"/*.sh; do
    [ -e "$script" ] || continue
    total=$((total+1))
    echo "---- $(basename "$script")"
    if bash "$script"; then pass=$((pass+1)); else echo "FAIL: $(basename "$script")"; FAILED=1; fi
  done
  echo "tutorial: $pass/$total"
  [ $pass -eq $total ]
}

case "$STAGE" in
  charts) do_charts || FAILED=1 ;;
  links) do_links || FAILED=1 ;;
  cli) do_cli || FAILED=1 ;;
  tutorial) do_tutorial || FAILED=1 ;;
  all)
    do_charts || FAILED=1
    do_links || FAILED=1
    do_cli || FAILED=1
    do_tutorial || FAILED=1
    ;;
  *) echo "用法: $0 [charts|links|cli|tutorial|all]"; exit 2 ;;
esac

[ $FAILED -eq 0 ] && echo "[doc-smoke] RESULT: PASS" || echo "[doc-smoke] RESULT: FAIL"
exit $FAILED
