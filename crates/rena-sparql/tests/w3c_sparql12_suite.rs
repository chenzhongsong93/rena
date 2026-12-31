//! 钉版本 W3C SPARQL 1.2 套件 runner（批 J T5 / ADR-J7 披露制起步；**批 S T6 /
//! ADR-S6 披露收官转停线**：raw ≥ 95.0% + 豁免 == 0 硬门禁，any_red panic 阻断 CI）
//!
//! 报告产出：`docs/ledger/conformance-sparql-1.2.md`（人读）+ `target/conformance-sparql-1.2.json`（机读）。
//! 口径：与 1.1 并跑（W3C conformance 要求）；豁免台账格式校验保留（sparql12-exemptions.tsv，
//! 空载为达标态——任何新增豁免即触 OverExempt 停线）；manifest 解析 / VERSION 钉版 /
//! 豁免台账格式三项硬校验（conf12_001~003 非 ignore 常跑）+ 门禁判定变异锁
//! （conf12_006 非 ignore 常跑，compute_gate_12 边界钉版）。
//!
//! 子套件分级（ADR-J7②）：
//! - 尽力跑：codepoint-escapes / expression / grouping / rdf11 / syntax / version
//! - 预留态评估：eval-triple-terms / syntax-triple-terms（±negative/positive）——SPARQL 1.2
//!   TRIPLE 语法（`<< >>`）查询面 v1 未实现，正语法/求值 fail 登记 v2 立项；
//!   negative 面因不支持而 pass 属「未验真 pass」，披露文档注明（诚实披露不伪造）
//! - v2 登记：lang-basedir（RDF 1.2 dir 语言标签交互）
//!
//! 红绿证据 + NO_PROXY + batch-base-commit（2ca91c2）纪律见测试头注释；
//! 红步 = 1.2 首跑失败清单（conf12_004 输出），绿步 = 披露报告 + 豁免登记。

use rena_sparql::w3c;
use std::path::PathBuf;

fn suite_dir() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/w3c-sparql12")
        .canonicalize()
        .expect("tests/conformance/w3c-sparql12 目录须存在（跑 scripts/vendor-sparql12-tests.mjs）")
}

fn exemptions_path() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/sparql12-exemptions.tsv")
}

fn workspace_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

// 覆盖:批 J T5（ADR-J7）——SPARQL 1.2 manifest 解析（mf:include 递归 10 子套件 + entries 展开）
#[test]
fn conf12_001_manifest_parse() {
    let m = w3c::load_manifest(&suite_dir().join("manifest.ttl")).unwrap();
    assert!(!m.entries.is_empty(), "sparql12 manifest 须有 entries");
    // 计分类 entry 数据齐备性（复用 1.1 口径：查询类 query 非空；UpdateEval 有 update spec）
    assert!(
        m.entries
            .iter()
            .filter(|e| !matches!(e.kind, w3c::TestKind::Skipped(_)))
            .all(|e| match e.kind {
                w3c::TestKind::UpdateEval => {
                    e.update.as_ref().is_some_and(|u| !u.request.is_empty())
                }
                _ => !e.query.is_empty(),
            }),
        "计分类 entry 数据齐备：查询类须 query 非空；UpdateEval 须 update spec 非空"
    );
    // 10 个子套件目录被递归展开（manifest.ttl include 10 子 manifest）
    let suites: std::collections::HashSet<_> = m.entries.iter().map(|e| e.suite.clone()).collect();
    assert!(
        suites.len() >= 10,
        "须递归展开 ≥10 个子套件，实际 {}",
        suites.len()
    );
    // 类型覆盖：查询类 + Update 类全部由 1.1 classify 覆盖（ADR-J7 复用基座）
    assert!(
        m.entries.iter().any(|e| e.kind == w3c::TestKind::Eval)
            && m.entries
                .iter()
                .any(|e| e.kind == w3c::TestKind::PositiveSyntax)
            && m.entries
                .iter()
                .any(|e| e.kind == w3c::TestKind::NegativeSyntax)
            && m.entries
                .iter()
                .any(|e| e.kind == w3c::TestKind::UpdateEval),
        "1.2 套件须含 Eval/±Syntax/UpdateEval 类（classify 复用 1.1 分类器）"
    );
}

// 覆盖:批 J T5（ADR-J7）——VERSION.txt 存在且含 commit SHA（防手改 vendored 文件）
#[test]
fn conf12_002_version_pinned() {
    let v = std::fs::read_to_string(suite_dir().join("VERSION.txt")).unwrap();
    assert!(v.contains("commit:"), "VERSION.txt 必须记录钉死 commit");
    assert!(
        v.matches(|c: char| c.is_ascii_hexdigit()).count() >= 40,
        "VERSION.txt 须含完整 40 位 SHA"
    );
}

// 覆盖:批 P T8（v2-H 验收口径）——lang-basedir 子套件 10/10 硬锁（非 ignored 常跑；
// dir 语言标签语法 + LANG/LANGDIR/hasLANG/hasLANGDIR/STRLANG/STRLANGDIR/DATATYPE/
// CONCAT/CONTAINS 函族 + its:dir 结果比较面）
#[test]
fn conf12_005_lang_basedir_suite() {
    let m = w3c::load_manifest(&suite_dir().join("lang-basedir/manifest.ttl")).unwrap();
    assert_eq!(m.entries.len(), 13, "lang-basedir manifest 条目数钉版");
    let mut fails = Vec::new();
    for e in &m.entries {
        if let Err(err) = w3c::run_entry(e) {
            fails.push(format!("{}: {err}", e.id));
        }
    }
    assert!(fails.is_empty(), "lang-basedir 须全绿: {fails:?}");
}

// 覆盖:批 J T5（ADR-J7）——豁免台账格式校验（三列齐全、理由 ≥10 字符、test_id 须命中 manifest）
#[test]
fn conf12_003_exemptions_valid() {
    let exempts = w3c::load_exemptions(&exemptions_path()).unwrap();
    for e in &exempts {
        assert!(
            !e.test_id.is_empty() && !e.category.is_empty() && e.reason.len() >= 10,
            "豁免必须三列齐全且理由 ≥10 字符: {e:?}"
        );
    }
    let m = w3c::load_manifest(&suite_dir().join("manifest.ttl")).unwrap();
    let ids: std::collections::HashSet<_> = m.entries.iter().map(|e| e.id.clone()).collect();
    for e in &exempts {
        assert!(
            ids.contains(&e.test_id),
            "豁免 test_id 未命中 manifest: {}",
            e.test_id
        );
    }
}

// 覆盖:批 J T5（ADR-J7）起步 + **批 S T6（ADR-S6）披露收官转停线**——SPARQL 1.2
// 硬门禁：raw ≥ 95.0% + 豁免 == 0（零豁免硬线对齐 RDF 1.2 铁律先例；批 Q1b 起实测
// 249/249 raw 100%/豁免 0，95% 留 12 条回归余量防套件升级扰动）。
// 门禁判定单源 = w3c::compute_gate_12 纯函数（深审 I-1 变异锁 conf12_006 钉边界）。
// 报告产出 docs/ledger/conformance-sparql-1.2.md + target/conformance-sparql-1.2.json；
// 豁免台账格式违规（conf12_003）与 manifest 解析失败仍会阻断。
#[test]
#[ignore = "CI 硬门禁：CI 跑 --ignored 触发，any_red panic 阻断；本地跑避免耗时"]
fn conf12_004_pass_rate_disclosure() {
    // ADR-S6 停线阈值（批 S T6 实测定死）：raw 95.0 留余量（实测 100%）、豁免零硬线
    const RAW_GATE_PCT: f64 = 95.0;
    let m = w3c::load_manifest(&suite_dir().join("manifest.ttl")).unwrap();
    let exemptions = w3c::load_exemptions(&exemptions_path()).unwrap();
    let r = w3c::run_manifest(&m, &exemptions);

    let raw = r.pass as f64 / r.total.max(1) as f64 * 100.0;
    let adj_denominator = r.total - r.exempted;
    let adj = r.pass as f64 / adj_denominator.max(1) as f64 * 100.0;
    // 门禁判定单源（compute_gate_12；报告/panic/JSON 全由此派生）
    let gate = w3c::compute_gate_12(raw, r.exempted);
    let ok = gate.is_pass();

    // 按套件聚合：逐 entry 实测（豁免只对失败生效，fail-closed）——
    // 实测通过 → pass；实测失败且有豁免 → 豁免失败；实测失败无豁免 → fail
    let mut per_suite: std::collections::BTreeMap<String, (usize, usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let exempt_ids: std::collections::HashSet<_> =
        exemptions.iter().map(|x| x.test_id.clone()).collect();
    for e in &m.entries {
        if matches!(e.kind, w3c::TestKind::Skipped(_)) {
            continue;
        }
        let slot = per_suite.entry(e.suite.clone()).or_default();
        slot.0 += 1;
        match w3c::run_entry(e) {
            Ok(()) => slot.1 += 1,
            Err(_) => {
                if exempt_ids.contains(&e.id) {
                    slot.3 += 1; // 豁免且失败
                } else {
                    slot.2 += 1; // 真失败
                }
            }
        }
    }

    let mut report = String::new();
    report.push_str("# W3C SPARQL 1.2 conformance 报告（批 J T5 / ADR-J7 起步；批 S T6 / ADR-S6 转停线：raw≥95.0% + 豁免==0）\n\n");
    report.push_str(
        "vendoring 形态：git fetch --depth 1 钉 commit 拷贝（w3c/rdf-tests sparql/sparql12/，\n",
    );
    report.push_str("PIN 3cbb83bd6d325bcddb1e2496037adb770a9cd769，VERSION.txt 同记录）。\n");
    report.push_str(
        "范围：manifest.ttl 全量加载（10 子套件 mf:include 递归）；runner 复用 1.1 泛化基座\n",
    );
    report.push_str("（load_manifest/classify/run_entry/run_manifest 路径化，1.1 入口零改动）。\n");
    report.push_str("口径：与 1.1 并跑（W3C conformance 要求）；批 S T6 起转 CI 硬门禁\n");
    report.push_str("（ADR-S6：raw≥95.0% + 豁免==0，豁免台账空载为达标态）。\n\n");
    report.push_str("| 指标 | 值 |\n|---|---|\n");
    report.push_str(&format!("| total（计分） | {} |\n", r.total));
    report.push_str(&format!("| pass | {} |\n", r.pass));
    report.push_str(&format!("| fail | {} |\n", r.fail));
    report.push_str(&format!("| 豁免 | {} |\n", r.exempted));
    report.push_str(&format!("| raw% | {raw:.1} |\n"));
    report.push_str(&format!("| 调整后%（扣豁免） | {adj:.1} |\n"));
    report.push_str(&format!(
        "| 门禁（raw≥{RAW_GATE_PCT:.1} + 豁免==0） | {} |\n",
        if ok { "PASS" } else { "FAIL" }
    ));
    report.push_str("\n## 分套件明细（total / pass / 豁免失败 / fail）\n\n");
    report.push_str("| 套件 | total | pass | 豁免失败 | fail |\n|---|---|---|---|---|\n");
    for (suite, (t, p, f, ef)) in &per_suite {
        report.push_str(&format!("| {suite} | {t} | {p} | {ef} | {f} |\n"));
    }
    report.push_str("\n## 范围裁剪跳过（skipped，不进分母）\n\n");
    if r.skipped.is_empty() {
        report.push_str("- 无（1.2 套件无 Protocol/CSV 类）\n");
    } else {
        for (reason, n) in &r.skipped {
            report.push_str(&format!("- {reason}: {n} 条\n"));
        }
    }
    report.push_str("\n## 失败清单（登记豁免后剩余 fail = 新实现面，v2 立项）\n\n");
    if r.failures.is_empty() {
        report.push_str("- 无\n");
    } else {
        for f in &r.failures {
            report.push_str(&format!("- FAIL {f}\n"));
        }
    }
    report.push_str("\n## 豁免台账\n\n见 `tests/conformance/sparql12-exemptions.tsv`。\n");
    // 豁免类别分布（披露制：裁剪类别统计，不参与停线计算——ADR-J7）
    let mut by_cat: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for x in &exemptions {
        *by_cat.entry(x.category.clone()).or_default() += 1;
    }
    report.push_str("\n## 豁免类别分布（披露制登记，逐条 fail-closed）\n\n");
    report.push_str("| 类别 | 条数 |\n|---|---|\n");
    for (c, n) in &by_cat {
        report.push_str(&format!("| {c} | {n} |\n"));
    }
    report.push_str("\n## 子套件分级评估结论（ADR-J7②）\n\n");
    report.push_str(
        "- codepoint-escapes / expression / grouping / rdf11 / syntax / version：尽力跑，\n",
    );
    report.push_str("  结果以上表与失败清单为准（诚实披露，不做假 100%）。\n");
    report.push_str(
        "- eval-triple-terms / syntax-triple-terms：SPARQL 1.2 TRIPLE 语法（`<< >>`）查询面\n",
    );
    report.push_str(
        "  v1 未实现（批 C 仅 RDF 数据面 turtle_star/ntriples_star 解析通路），正语法/求值\n",
    );
    report.push_str(
        "  fail 登记 v2 立项；negative 面因语法不支持而 pass 属「未验真 pass」（不构成正\n",
    );
    report.push_str("  面能力证据，披露注明）。\n");
    report.push_str(
        "- lang-basedir：RDF 1.2 dir 语言标签（`@dir`）与 base IRI 交互实现面 v1 未实现，v2 立项。\n",
    );
    report.push_str("\n## 钉版本\n\n");
    report.push_str("- W3C rdf-tests commit: `3cbb83bd6d325bcddb1e2496037adb770a9cd769`\n");
    report.push_str("- vendored 路径：`tests/conformance/w3c-sparql12/`（VERSION.txt 同记录）\n");

    let json = serde_json::json!({
        "total": r.total,
        "pass": r.pass,
        "fail": r.fail,
        "exempted": r.exempted,
        "raw_pct": raw,
        "adjusted_pct": adj,
        "skipped": r.skipped,
        "failures": r.failures,
        "exemption_categories": by_cat,
        "suite": "sparql12",
        "gate": if ok { "PASS" } else { "FAIL" },
        "gate_rule": "raw>=95.0 && exempted==0（批 S T6 / ADR-S6）",
        "raw_gate_pct": RAW_GATE_PCT,
    });

    let ledger_dir = workspace_root().join("docs/ledger");
    std::fs::create_dir_all(&ledger_dir).ok();
    let target_dir = workspace_root().join("target");
    std::fs::create_dir_all(&target_dir).ok();
    std::fs::write(ledger_dir.join("conformance-sparql-1.2.md"), &report).unwrap();
    std::fs::write(
        target_dir.join("conformance-sparql-1.2.json"),
        serde_json::to_string_pretty(&json).unwrap(),
    )
    .unwrap();

    eprintln!(
        "SPARQL 1.2 suite: total={} pass={} fail={} exempted={} raw={raw:.1}% adj={adj:.1}% gate={}",
        r.total, r.pass, r.fail, r.exempted,
        if ok { "PASS" } else { "FAIL" }
    );
    for f in &r.failures {
        eprintln!("  FAIL {f}");
    }

    // 硬门禁（CI门禁规则.md §4，批 S T6 / ADR-S6）：raw<95.0% 或 豁免>0 → panic 阻断 CI
    match gate {
        w3c::Gate::Pass => {}
        w3c::Gate::OverExempt => panic!(
            "SPARQL 1.2 豁免 {} 条 > 0 停线（零豁免硬线，ADR-S6）——见 docs/ledger/conformance-sparql-1.2.md",
            r.exempted
        ),
        w3c::Gate::FailRaw => panic!(
            "SPARQL 1.2 raw 通过率 {raw:.1}% < 95.0% 停线（ADR-S6，pass={} total={}）——见 docs/ledger/conformance-sparql-1.2.md",
            r.pass, r.total
        ),
        other => panic!("SPARQL 1.2 门禁未过: {other:?}"),
    }
}

// 覆盖:批 S T6（ADR-S6）门禁判定变异锁（非 --ignored——常规 CI 必跑）：
// compute_gate_12 边界钉版。红：门禁判定若内联于 --ignored 测试，「门禁删除/
// 阈值放宽」变异可在常规 CI 存活；绿：判定抽纯函数，本测试钉死全部边界。
#[test]
fn conf12_006_gate_compute_mutation_lock() {
    use w3c::Gate;
    // 豁免边界：1 → OverExempt；0 → 非 OverExempt（零豁免硬线）
    assert_eq!(
        w3c::compute_gate_12(100.0, 1),
        Gate::OverExempt,
        "豁免 1 条必须 OVER-EXEMPT（零豁免硬线，ADR-S6）"
    );
    assert_ne!(
        w3c::compute_gate_12(100.0, 0),
        Gate::OverExempt,
        "豁免 0 不得 OVER-EXEMPT"
    );
    // raw 边界：94.9 → FailRaw；95.0（恰阈值）→ Pass
    assert_eq!(
        w3c::compute_gate_12(94.9, 0),
        Gate::FailRaw,
        "raw 94.9% 必须 FAIL（停线 95.0%）"
    );
    assert_eq!(
        w3c::compute_gate_12(95.0, 0),
        Gate::Pass,
        "raw 95.0% 恰达阈值须 PASS"
    );
    // 全过 → Pass（当前实测口径：raw 100%/豁免 0）
    assert!(w3c::compute_gate_12(100.0, 0).is_pass());
}
