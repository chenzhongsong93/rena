#!/usr/bin/env node
/**
 * 钉版本 W3C SPARQL 1.1 套件 vendoring（批 D T9；沿用批 C 决策 D2 模式）。
 *
 * 用法：node scripts/vendor-sparql-tests.mjs
 * 更新流程：改 PIN 的 commit SHA → 重跑本脚本 → 重跑 runner 刷新
 *           tests/conformance/sparql11-exemptions.tsv → 单独 PR 评审。
 *
 * 决策 D2 全流程：钉 commit 拷贝（非 submodule），产物入 tests/conformance/w3c-sparql11/
 * 并 git 提交。源为 w3c/rdf-tests 仓的 sparql/sparql11/ 子目录（query/update/results/
 * fed 全套 manifest；runner 只跑 query 范围，Update/Protocol 类按设计裁剪跳过）。
 *
 * SHA 占位在 2026-11-28 对标 W3C 主干复钉（git ls-remote <repo> HEAD）：
 *   - rdf-tests: 3cbb83bd6d325bcddb1e2496037adb770a9cd769
 *
 * 网络受限环境：若 git fetch 失败，本脚本抛错；运维侧需在 CI 环境补全量 vendoring。
 * 此处不伪造 SHA、不静默降级——D2 硬约束。
 */
import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..");
const OUT = path.join(ROOT, "tests/conformance/w3c-sparql11");
const TMP = path.join(ROOT, "target/w3c-sparql-vendor-tmp");

// 钉死 commit（升级走单独 PR；SHA 必须 40 位全形）。
// 2026-11-28 实测 HEAD：
//   $ git ls-remote https://github.com/w3c/rdf-tests.git HEAD
//   3cbb83bd6d325bcddb1e2496037adb770a9cd769  HEAD
const PIN = {
  repo: "https://github.com/w3c/rdf-tests.git",
  commit: "3cbb83bd6d325bcddb1e2496037adb770a9cd769",
  // 源路径 → 本地目录名（整棵 sparql11 子树：各套件 manifest.ttl + 顶层 manifest-all.ttl）
  copies: [["sparql/sparql11", "."]],
};

function fetchAt(repo, commit) {
  fs.rmSync(TMP, { recursive: true, force: true });
  fs.mkdirSync(TMP, { recursive: true });
  const git = (args) => execFileSync("git", args, { cwd: TMP, stdio: "inherit" });
  git(["init", "-q"]);
  git(["config", "core.autocrlf", "false"]);
  git(["config", "core.eol", "lf"]);
  git(["remote", "add", "origin", repo]);
  git(["fetch", "--depth", "1", "origin", commit]);
  git(["checkout", "-q", "FETCH_HEAD"]);
}

if (!/^[0-9a-f]{40}$/.test(PIN.commit)) {
  throw new Error(`commit SHA 未钉或非法: ${PIN.repo} → ${PIN.commit}`);
}
fetchAt(PIN.repo, PIN.commit);
for (const [src, dst] of PIN.copies) {
  const dstPath = path.join(OUT, dst);
  fs.rmSync(dstPath, { recursive: true, force: true });
  fs.cpSync(path.join(TMP, src), dstPath, { recursive: true });
  console.log(`  ${PIN.repo} ${src} → tests/conformance/w3c-sparql11/${dst}`);
}

// VERSION.txt：钉死 commit 记录（防手改 vendored 文件；CONF-005 背书）
const versionLines = [
  `# vendored W3C SPARQL 1.1 套件版本（批 D T9 / 决策 D2；手改 vendored 文件违反流程）`,
  ``,
  `## 全量 vendored 套件（git fetch --depth 1 钉 commit 拷贝）`,
  `repo: ${PIN.repo}`,
  `commit: ${PIN.commit}`,
  `subdir: sparql/sparql11`,
  `fetched: ${new Date().toISOString().slice(0, 10)}`,
  ``,
  `## 范围说明`,
  `整棵 sparql11/ 子树入库（query/update/results/fed 全部 manifest）；`,
  `runner（crates/rena-sparql/src/w3c/）以 manifest-all.ttl 为根递归 mf:include，`,
  `Update/Protocol/GraphStoreProtocol/ServiceDescription/CSV 类测试按 v1 范围裁剪跳过`,
  `（记 skipped，不计入通过率分母，见 docs/ledger/conformance-sparql-1.1.md）。`,
];
fs.writeFileSync(path.join(OUT, "VERSION.txt"), versionLines.join("\n") + "\n");

console.log(`\nvendored → ${OUT}`);
