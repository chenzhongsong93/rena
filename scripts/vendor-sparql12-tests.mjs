#!/usr/bin/env node
/**
 * 钉版本 W3C 新标准套件 vendoring（批 J T5 / ADR-J7；沿用批 D T9 vendor-sparql-tests.mjs
 * 决策 D2 模式：PIN 钉 commit 拷贝（非 submodule），产物入 git）。
 *
 * 三路 vendoring（各自 PIN + VERSION.txt）：
 *   1. SPARQL 1.2   ← w3c/rdf-tests  sparql/sparql12/  → tests/conformance/w3c-sparql12/
 *      （10 子套件：codepoint-escapes/eval-triple-terms/expression/grouping/lang-basedir/
 *        rdf11/syntax-triple-terms-negative/syntax-triple-terms-positive/syntax/version；
 *        manifest.ttl 机制与 1.1 同构，mf:include 递归挂载）
 *   2. RDF 1.2      ← w3c/rdf-tests  rdf/rdf12/        → tests/conformance/w3c-rdf12/
 *      （rdf-turtle/rdf-n-triples/rdf-n-quads/rdf-trig/rdf-xml/rdf-semantics 语法+求值，
 *        含 Turtle-star/N-Triples-star 语法用例——RDF 1.2-star 评估语料）
 *   3. SHACL 1.2    ← w3c/data-shapes shacl12-test-suite/ → tests/conformance/w3c-shacl12/
 *      （tests/core 与 SHACL 1.1 Core 98 条重叠面 + node-expr/rules/sparql 新增面；
 *        sht:Validate 条目结构同 data-shapes-test-suite 1.0，runner 可复用）
 *
 * 用法：node scripts/vendor-sparql12-tests.mjs
 * 更新流程：改 PIN 的 commit SHA → 重跑本脚本 → 重跑对应 runner 刷新豁免 TSV → 单独 PR 评审。
 *
 * SHA 占位在 2026-08-12 实测取 HEAD 钉死（git ls-remote <repo> HEAD）：
 *   - rdf-tests:    12774b0ebb385d17651b396654b19254d0fefbfa
 *   - data-shapes:  e257965abf72780bf656793def4d46bf72144ff3（批 R T1 复钉 2026-08-18 →
 *     3a6d8328081f733ab6ef4e3d9069caaa5e93573a：core/sparql 零变化、node-expr 1 行
 *     语义修正、90 文件全在 rules/〔批 S 语料刷新〕——计分面零扰动）
 *
 * 网络受限环境：若 git fetch 失败，本脚本抛错（不伪造 SHA、不静默降级——D2 硬约束）；
 * 产物入库后 CI 零网络依赖（R5 处置）。
 */
import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..");
const TMP = path.join(ROOT, "target/w3c-vendor-tmp");

// 钉死 commit（升级走单独 PR；SHA 必须 40 位全形）。
// 2026-08-12 实测 HEAD 钉死；2026-08-18 批 R T1 复钉 data-shapes（差异全在 rules/）：
//   $ git ls-remote https://github.com/w3c/rdf-tests.git HEAD
//   12774b0ebb385d17651b396654b19254d0fefbfa  HEAD
//   $ git ls-remote https://github.com/w3c/data-shapes.git HEAD
//   3a6d8328081f733ab6ef4e3d9069caaa5e93573a  HEAD
const SOURCES = [
  {
    repo: "https://github.com/w3c/rdf-tests.git",
    commit: "3cbb83bd6d325bcddb1e2496037adb770a9cd769",
    copies: [["sparql/sparql12", "tests/conformance/w3c-sparql12"]],
    version: {
      header: "# vendored W3C SPARQL 1.2 套件版本（批 J T5 / ADR-J7；手改 vendored 文件违反流程）",
      subdir: "sparql/sparql12",
      note: "整棵 sparql12/ 子树入库（10 子套件 + 顶层 manifest.ttl）；runner 复用\ncrates/rena-sparql/src/w3c/ 泛化基座（load_manifest/run_manifest 已路径化），\n首轮跑通比例披露制（docs/ledger/conformance-sparql-1.2.md），不设硬阈值。",
    },
  },
  {
    repo: "https://github.com/w3c/rdf-tests.git",
    commit: "3cbb83bd6d325bcddb1e2496037adb770a9cd769",
    copies: [["rdf/rdf12", "tests/conformance/w3c-rdf12"]],
    version: {
      header: "# vendored W3C RDF 1.2 套件版本（批 J T5 / ADR-J7；手改 vendored 文件违反流程）",
      subdir: "rdf/rdf12",
      note: "整棵 rdf12/ 子树入库（rdf-turtle/rdf-n-triples/rdf-n-quads/rdf-trig/\nrdf-xml/rdf-semantics 语法+求值 + reports）；RDF 1.2-star 评估语料\n（批 C triple term 解析通路已就位：turtle_star/ntriples_star）。",
    },
  },
  {
    repo: "https://github.com/w3c/data-shapes.git",
    commit: "b59a977a336fd7e99a1312318923fc2ceaca7ba8",
    copies: [["shacl12-test-suite", "tests/conformance/w3c-shacl12"]],
    version: {
      header: "# vendored W3C SHACL 1.2 测试套件版本（批 J T5 / ADR-J7；手改 vendored 文件违反流程）",
      subdir: "shacl12-test-suite",
      note: "整棵 shacl12-test-suite/ 子树入库（tests/manifest.ttl 顶层挂载：core + node-expr +\nsparql；rules/ 为独立 manifest-rules.ttl 不挂载主 manifest——归批次 S）；\nsht:Validate 条目结构与 data-shapes-test-suite 1.0 同构，rena-shacl w3c runner 可复用；\n批 R 接入结论见 docs/ledger/conformance-shacl-1.2.md（评估结论 shacl-1.2-rdf12-star-eval.md）。",
    },
  },
];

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

for (const src of SOURCES) {
  if (!/^[0-9a-f]{40}$/.test(src.commit)) {
    throw new Error(`commit SHA 未钉或非法: ${src.repo} → ${src.commit}`);
  }
  console.log(`\n== ${src.repo} @ ${src.commit}`);
  fetchAt(src.repo, src.commit);
  for (const [sdir, ddir] of src.copies) {
    const dstPath = path.join(ROOT, ddir);
    fs.rmSync(dstPath, { recursive: true, force: true });
    fs.cpSync(path.join(TMP, sdir), dstPath, { recursive: true });
    console.log(`  ${sdir} → ${ddir}`);
    // VERSION.txt：钉死 commit 记录（防手改 vendored 文件；与 vendor-sparql-tests.mjs 同契约）
    const versionLines = [
      src.version.header,
      ``,
      `## 全量 vendored 套件（git fetch --depth 1 钉 commit 拷贝）`,
      `repo: ${src.repo}`,
      `commit: ${src.commit}`,
      `subdir: ${src.version.subdir}`,
      `fetched: ${new Date().toISOString().slice(0, 10)}`,
      ``,
      `## 范围说明`,
      src.version.note,
    ];
    fs.writeFileSync(path.join(dstPath, "VERSION.txt"), versionLines.join("\n") + "\n");
  }
}

console.log(`\nvendored → 完成（SPARQL 1.2 / RDF 1.2 / SHACL 1.2 三路）`);
