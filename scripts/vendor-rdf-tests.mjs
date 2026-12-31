#!/usr/bin/env node
/**
 * 钉版本 W3C rdf-tests vendoring（批 C 决策 D2）。
 *
 * 用法：node scripts/vendor-rdf-tests.mjs
 * 更新流程：改 PINS 的 commit SHA → 重跑本脚本 → 重跑 runner 刷新 exemptions.tsv
 *           → 单独 PR 评审（规格 §Task8 Step 3a）。
 *
 * 决策 D2 全流程：钉 commit 拷贝（非 submodule），产物入 tests/conformance/w3c/ 并 git 提交。
 * - rdf-tests 五套件（ntriples/nquads/turtle/trig/rdfxml）manifest.ttl 走自家 TurtleParser
 *   dogfooding（CONF-001 背书）。
 * - json-ld-api 的 toRdf manifest 为 JSON-LD 格式，走 JsonLdParser 加载。
 * - RDFa 官方仓（w3c/rdfa-tests）实测 404 不存在 → optional 降级：手工最小子集
 *   tests/conformance/w3c/rdfa/ + exemptions.tsv 登记偏差（不静默）。
 *
 * SHA 占位在 2026-11-28 对标 W3C 主干复钉（git ls-remote <repo> HEAD）：
 *   - rdf-tests:        3cbb83bd6d325bcddb1e2496037adb770a9cd769
 *   - json-ld-api:      fd4f7eb41f679fb73a54923143c473c3a1d06093
 *   - rdfa-tests:       仓不存在（404），optional 跳过走手工子集
 *
 * 网络受限环境：若 git fetch 失败，本脚本抛错；运维侧需在 CI 环境补全量 vendoring。
 * 此处不伪造 SHA、不静默降级——D2 硬约束。
 */
import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..");
const OUT = path.join(ROOT, "tests/conformance/w3c");
const TMP = path.join(ROOT, "target/w3c-vendor-tmp");

// 钉死 commit（升级走单独 PR；SHA 必须 40 位全形）。
// 2026-11-28 实测 HEAD：
//   $ git ls-remote https://github.com/w3c/rdf-tests.git HEAD
//   3cbb83bd6d325bcddb1e2496037adb770a9cd769  HEAD
//   $ git ls-remote https://github.com/w3c/json-ld-api.git HEAD
//   fd4f7eb41f679fb73a54923143c473c3a1d06093  HEAD
const PINS = [
  {
    repo: "https://github.com/w3c/rdf-tests.git",
    commit: "3cbb83bd6d325bcddb1e2496037adb770a9cd769",
    copies: [
      // 五套件源路径 → 本地目录名（runner 按 <name>/manifest.ttl 加载）
      ["rdf/rdf11/rdf-n-triples", "ntriples"],
      ["rdf/rdf11/rdf-n-quads", "nquads"],
      ["rdf/rdf11/rdf-turtle", "turtle"],
      ["rdf/rdf11/rdf-trig", "trig"],
      ["rdf/rdf11/rdf-xml", "rdfxml"],
    ],
  },
  {
    repo: "https://github.com/w3c/json-ld-api.git",
    commit: "fd4f7eb41f679fb73a54923143c473c3a1d06093",
    // toRdf 套件：tests/toRdf/*.jsonld + tests/toRdf-manifest.jsonld + tests/context.jsonld
    // runner 用 toRdf-manifest.jsonld 作为 manifest，context.jsonld 必须随行
    copies: [
      ["tests/toRdf", "jsonld/toRdf"],
      ["tests/toRdf-manifest.jsonld", "jsonld/toRdf-manifest.jsonld"],
      ["tests/context.jsonld", "jsonld/context.jsonld"],
    ],
  },
  // RDFa 官方测试集——w3c/rdfa-tests 仓实测 404（不存在）。
  // optional：拉取失败降级手工子集 + exemptions.tsv 登记偏差（不静默）。
  {
    repo: "https://github.com/w3c/rdfa-tests.git",
    commit: "0000000000000000000000000000000000000000", // 占位：仓不存在
    copies: [[".", "rdfa"]],
    optional: true,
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

let fetchedAny = false;
for (const pin of PINS) {
  // RDFa 占位 SHA 直接跳过 fetch（仓 404）；手工子集由 separate 步骤落盘
  if (!/^[0-9a-f]{40}$/.test(pin.commit) || pin.commit === "0".repeat(40)) {
    if (pin.optional) {
      console.warn(`optional suite 占位 SHA，跳过 fetch（走手工子集）: ${pin.repo}`);
      continue;
    }
    throw new Error(`commit SHA 未钉或非法: ${pin.repo} → ${pin.commit}`);
  }
  try {
    fetchAt(pin.repo, pin.commit);
    fetchedAny = true;
  } catch (e) {
    if (pin.optional) {
      console.warn(`optional suite 拉取失败，降级手工子集: ${pin.repo}\n  ${e.message}`);
      continue;
    }
    throw e;
  }
  for (const [src, dst] of pin.copies) {
    const dstPath = path.join(OUT, dst);
    fs.rmSync(dstPath, { recursive: true, force: true });
    fs.cpSync(path.join(TMP, src), dstPath, { recursive: true });
    console.log(`  ${pin.repo} ${src} → ${dst}`);
  }
}

// VERSION.txt：钉死 commit 记录（防手改 vendored 文件；CONF-005 背书）
const versionLines = [
  `# vendored W3C 套件版本（决策 D2；手改 vendored 文件违反流程）`,
  ``,
  `## 全量 vendored 套件（git fetch --depth 1 钉 commit 拷贝）`,
];
for (const p of PINS) {
  if (p.optional && !/^[0-9a-f]{40}$/.test(p.commit)) {
    versionLines.push(`repo: ${p.repo}`);
    versionLines.push(`commit: ${p.commit}  （仓不存在/占位，走手工子集）`);
  } else {
    versionLines.push(`repo: ${p.repo}`);
    versionLines.push(`commit: ${p.commit}`);
  }
}
versionLines.push(`fetched: ${new Date().toISOString().slice(0, 10)}`);
versionLines.push(``);
versionLines.push(`## RDFa 套件`);
versionLines.push(`w3c/rdfa-tests 仓实测 404（不存在）；tests/conformance/w3c/rdfa/ 为手工最小子集，`);
versionLines.push(`由 rena-rdf RDFa 解析器（批 C T6）覆盖的核心属性构造，不伪造 SHA。`);
versionLines.push(`全量 RDFa 套件待 W3C 发布新仓后由 CI 环境补。`);
fs.writeFileSync(path.join(OUT, "VERSION.txt"), versionLines.join("\n") + "\n");

// exemptions.tsv 骨架（不覆盖已存在——保 runner 填写的真实豁免）
if (!fs.existsSync(path.join(OUT, "exemptions.tsv"))) {
  fs.writeFileSync(
    path.join(OUT, "exemptions.tsv"),
    "# suite\ttest_id\treason（≥10 字符；不允许静默豁免）\n",
  );
}

console.log(`\nvendored → ${OUT}`);
if (!fetchedAny) {
  console.warn("警告：未拉取任何远程套件（网络受限？）——仅落 VERSION.txt + exemptions.tsv 骨架。");
}
