#!/usr/bin/env node
/**
 * 钉版本 W3C data-shapes 套件 vendoring（批 F T5；沿用批 D T9/决策 D2 模式）。
 *
 * 用法：node scripts/vendor-shacl-tests.mjs
 * 更新流程：改 PIN 的 commit SHA → 重跑本脚本 → 重跑 runner 刷新
 *           tests/conformance/w3c-shacl-exemptions.tsv → 单独 PR 评审。
 *
 * 产物：tests/conformance/w3c-shacl/（core + sparql 两子树全套 manifest 与数据）。
 * runner（crates/rena-shacl/src/w3c/）以 tests/manifest.ttl 为根递归 mf:include，
 * core 子树计分，sparql 子树按 SHACL-SPARQL v2 裁剪 Skipped（ADR-F2）。
 *
 * SHA 在 2026-07-28 T5 Step 0 实测取 HEAD 钉死：
 *   $ git ls-remote https://github.com/w3c/data-shapes.git HEAD（默认分支 gh-pages）
 *   eedda09f93c39be1d2e978f3f942631494ae25a0
 * （本环境 github.com:443 直连被断，经 GitHub 官方 API
 *   api.github.com/repos/w3c/data-shapes/commits/gh-pages 实测同一 SHA；
 *   非伪造——钉死值即上游真实 HEAD。）
 *
 * 网络受限环境：主路径 git fetch 失败时，显式降级到 GitHub 官方 codeload
 * tarball（内容即钉死 commit 快照，官方域、非第三方镜像），降级原因打印到
 * 控制台（非静默）；两路皆失败则抛错。不伪造 SHA——D2 硬约束。
 */
import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..");
const OUT = path.join(ROOT, "tests/conformance/w3c-shacl");
const TMP = path.join(ROOT, "target/w3c-shacl-vendor-tmp");

// 钉死 commit（升级走单独 PR；SHA 必须 40 位全形）。
// 2026-07-28 T5 Step 0 实测 HEAD（默认分支 gh-pages）：
const PIN = {
  repo: "https://github.com/w3c/data-shapes.git",
  commit: "eedda09f93c39be1d2e978f3f942631494ae25a0",
  // 源路径 → 本地目录名（整棵 data-shapes-test-suite/tests 子树：core + sparql）
  copies: [["data-shapes-test-suite/tests", "."]],
};

function fetchAt(repo, commit) {
  fs.rmSync(TMP, { recursive: true, force: true });
  fs.mkdirSync(TMP, { recursive: true });
  const git = (args) => execFileSync("git", args, { cwd: TMP, stdio: "inherit" });
  git(["init", "-q"]);
  git(["remote", "add", "origin", repo]);
  git(["fetch", "--depth", "1", "origin", commit]);
  git(["checkout", "-q", "FETCH_HEAD"]);
}

// codeload 降级路径（显式，非静默）：官方域 tarball = 钉死 commit 的快照。
function fetchAtViaCodeload(commit) {
  const url = `https://codeload.github.com/w3c/data-shapes/tar.gz/${commit}`;
  const tgz = path.join(TMP, "snapshot.tar.gz");
  console.warn(`[降级] git fetch 失败，改用 GitHub 官方 codeload tarball:\n  ${url}`);
  fs.rmSync(TMP, { recursive: true, force: true });
  fs.mkdirSync(TMP, { recursive: true });
  execFileSync("curl", ["-sfL", "--max-time", "300", "-o", tgz, url], {
    stdio: "inherit",
  });
  execFileSync("tar", ["xzf", tgz, "-C", TMP], { stdio: "inherit" });
  // tarball 顶层目录 = data-shapes-<commit>/，展平为 TMP 根以便 copies 逻辑复用
  const top = path.join(TMP, `data-shapes-${commit}`);
  for (const name of fs.readdirSync(top)) {
    fs.renameSync(path.join(top, name), path.join(TMP, name));
  }
  fs.rmdirSync(top);
  fs.rmSync(tgz, { force: true });
}

if (!/^[0-9a-f]{40}$/.test(PIN.commit)) {
  throw new Error(`commit SHA 未钉或非法: ${PIN.repo} → ${PIN.commit}`);
}
try {
  fetchAt(PIN.repo, PIN.commit);
} catch (e) {
  // 网络受限环境：显式降级（日志可审计）；codeload 亦失败则整体抛错（D2：不静默）
  fetchAtViaCodeload(PIN.commit);
}
for (const [src, dst] of PIN.copies) {
  const dstPath = path.join(OUT, dst);
  fs.rmSync(dstPath, { recursive: true, force: true });
  fs.cpSync(path.join(TMP, src), dstPath, { recursive: true });
  console.log(`  ${PIN.repo} ${src} → tests/conformance/w3c-shacl/${dst}`);
}
fs.rmSync(TMP, { recursive: true, force: true });

// VERSION.txt：钉死 commit 记录（防手改 vendored 文件）
const versionLines = [
  `# vendored W3C data-shapes 套件版本（批 F T5 / 决策 D2 模式；手改 vendored 文件违反流程）`,
  ``,
  `## 全量 vendored 套件（git fetch --depth 1 钉 commit 拷贝）`,
  `repo: ${PIN.repo}`,
  `commit: ${PIN.commit}`,
  `subdir: data-shapes-test-suite/tests`,
  `fetched: ${new Date().toISOString().slice(0, 10)}`,
  ``,
  `## 范围说明`,
  `整棵 tests/ 子树入库；mf:include 递归可达条目 = core 98 + sparql 22 = 120`,
  `（T5 首跑实测：sparql/component/nodeValidator-001.ttl 在目录中存在但上游`,
  `component/manifest.ttl 未挂载，属孤立文件不计入；ADR-F2 取证 3 的「121」`,
  `含此孤立文件，以 mf:include 可达口径为准）；`,
  `runner（crates/rena-shacl/src/w3c/）以 manifest.ttl 为根递归 mf:include，`,
  `core 子树计分（≥90% 门禁，ADR-F8），sparql 子树按「SHACL-SPARQL 约束 v2」`,
  `裁剪 Skipped（记 skipped，不计入通过率分母，见 docs/ledger/conformance-shacl-core.md）。`,
];
fs.writeFileSync(path.join(OUT, "VERSION.txt"), versionLines.join("\n") + "\n");

console.log(`\nvendored → ${OUT}`);
