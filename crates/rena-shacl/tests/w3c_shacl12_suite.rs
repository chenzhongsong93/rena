//! 钉版本 W3C SHACL 1.2 套件 runner（批 R T1 / ADR-R1 披露制起步；**批 S T6 /
//! ADR-S6 披露收官转停线**：raw ≥ 95.0% + 豁免 == 0 硬门禁，any_red panic 阻断 CI）
//!
//! 报告产出：`docs/ledger/conformance-shacl-1.2.md`（人读）+ `target/conformance-shacl12.json`（机读）。
//! 口径：与 SHACL 1.1 并跑；批 S T6 起转 CI 硬门禁（ADR-S6：raw≥95.0% + 豁免==0，
//! 豁免台账空载为达标态——任何新增豁免即触 OverExempt 停线）；manifest 解析 /
//! VERSION 钉版 / 豁免台账格式三项硬校验（conf_shacl12_001~003 非 ignore 常跑）+
//! 门禁判定变异锁（conf_shacl12_005 非 ignore 常跑，compute_gate 边界钉版）。
//!
//! 计分面 = 顶层 manifest 挂载的 core + inference-rules + node-expr + sparql（**605 条** =
//! core 173 Validate + inference-rules 48〔42 Infer + 6 Validate〕+
//! node-expr 284〔276 EvalNodeExpr + 8 Validate〕+ sparql 100 Validate，
//! mf:include 可达口径；core/node 四孤立文件 in-002/in-003/xone-002/xone-003 与
//! inference-rules/rdfs/rdfs1.ttl 上游未挂载不计——1.1 nodeValidator-001 先例）；
//! sparql-rl/ 子树（原 rules/）已迁出由 rena-owl 承接，顶层 manifest 天然隔离。
//!
//! 红绿证据：PIN 复钉 2026-11-28 `b59a977a336fd7e99a1312318923fc2ceaca7ba8`
//! （原 `sparql/rules/` 升级为顶层 `inference-rules/`、原 `rules/` 迁至 `sparql-rl/`）。

use rena_shacl::w3c;
use std::path::PathBuf;

mod common;

fn suite_dir() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/w3c-shacl12/tests")
        .canonicalize()
        .expect("tests/conformance/w3c-shacl12/tests 目录须存在（跑 scripts/vendor-sparql12-tests.mjs）")
}

fn exemptions_path() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/shacl12-exemptions.tsv")
}

fn workspace_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

// 覆盖:批 R T1（ADR-R1）——SHACL 1.2 manifest 解析（mf:include 递归 + 条目类型分派）
// 计数钉版（复钉 b59a977a 实测，mf:include 可达口径）：core 173 Validate /
// inference-rules 48（42 Infer + 6 Validate）/ node-expr/shnex 142 + shnex-sparql 112 +
// custom 22 EvalNodeExpr + constraints 8 Validate / sparql 100 Validate = 605 条
#[test]
fn conf_shacl12_001_manifest_parse() {
    let entries = w3c::load_manifest(&suite_dir()).expect("manifest 解析");
    let counted = entries.iter().filter(|e| e.skipped.is_none()).count();
    let skipped = entries.iter().filter(|e| e.skipped.is_some()).count();
    assert_eq!(
        counted, 605,
        "计分面 = core 173 + inference-rules 48 + node-expr 284 + sparql 100"
    );
    assert_eq!(skipped, 0, "范围外裁剪清零");
    // 类型分布：Validate 287 / EvalNodeExpr 276 / Infer 42
    let validate = entries
        .iter()
        .filter(|e| e.skipped.is_none() && e.kind == w3c::EntryKind::Validate)
        .count();
    let eval_node_expr = entries
        .iter()
        .filter(|e| e.kind == w3c::EntryKind::EvalNodeExpr)
        .count();
    assert_eq!(
        validate, 287,
        "Validate = core 173 + node-expr/constraints 8 + sparql 100 + inference-rules 6"
    );
    assert_eq!(
        eval_node_expr, 276,
        "EvalNodeExpr = shnex 142 + shnex-sparql 112 + custom 22"
    );
    let infer = entries
        .iter()
        .filter(|e| e.kind == w3c::EntryKind::Infer)
        .count();
    assert_eq!(infer, 42, "Infer = inference-rules 36 + rdfs 6");
    let infer_payload = entries.iter().filter(|e| e.infer.is_some()).count();
    assert_eq!(infer_payload, 42, "Infer 载荷全装载");
    // 外部结果图形态抽检（layers-example）；内联列表形态抽检（rectangle-simple）
    let layers = entries
        .iter()
        .find(|e| e.id.contains("layers-example"))
        .expect("layers-example 存在");
    assert!(
        layers.infer.as_ref().unwrap().expected_graph.is_some(),
        "layers-example = 外部结果图形态"
    );
    let rect = entries
        .iter()
        .find(|e| e.id.contains("rectangle-simple"))
        .expect("rectangle-simple 存在");
    assert_eq!(rect.infer.as_ref().unwrap().expected_triples.len(), 1);
    // 子套件分布抽检
    let n = |prefix: &str| {
        entries
            .iter()
            .filter(|e| e.suite == prefix && e.skipped.is_none())
            .count()
    };
    assert_eq!(n("node-expr/shnex"), 142);
    assert_eq!(n("node-expr/shnex-sparql"), 112);
    assert_eq!(n("node-expr/constraints"), 8);
    assert_eq!(n("node-expr/custom"), 22);
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.suite.starts_with("core") && e.skipped.is_none())
            .count(),
        173
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.suite.starts_with("sparql") && e.skipped.is_none())
            .count(),
        100,
        "sparql Validate 面"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.suite.starts_with("inference-rules") && e.skipped.is_none())
            .count(),
        48,
        "inference-rules 全量挂载（42 Infer + 6 Validate）"
    );
    // EvalNodeExpr 载荷抽检（constant-literal：常量字面量双向；list-empty：rdf:nil 常量）
    let cl = entries
        .iter()
        .find(|e| e.id == "node-expr/shnex#constant-literal")
        .expect("constant-literal 存在");
    let case = cl.node_expr.as_ref().expect("EvalNodeExpr 载荷");
    assert!(matches!(&case.expr, rena_rdf::term::Term::Literal(l) if l.lexical == "42"));
    assert_eq!(case.expected_nodes.len(), 1);
    assert!(
        matches!(&case.expected_nodes[0], rena_rdf::term::Term::Literal(l) if l.lexical == "42")
    );
    let le = entries
        .iter()
        .find(|e| e.id == "node-expr/shnex#list-empty")
        .expect("list-empty 存在");
    let le_case = le.node_expr.as_ref().expect("EvalNodeExpr 载荷");
    assert!(
        matches!(&le_case.expr, rena_rdf::term::Term::NamedNode(n) if n.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil"),
        "空列表表达式 = 常量 rdf:nil"
    );
    assert_eq!(le_case.expected_nodes.len(), 1, "期望 ( rdf:nil ) 单节点");
    // scope-* / focusNode / ignoreOrder 装载面（套件实测 1+9+7 处）
    assert!(
        entries
            .iter()
            .any(|e| e.node_expr.as_ref().is_some_and(|c| !c.scope.is_empty())),
        "sht:scope-* 动态谓语须装载"
    );
    assert!(entries
        .iter()
        .any(|e| e.node_expr.as_ref().is_some_and(|c| c.focus.is_some())));
    assert!(entries
        .iter()
        .any(|e| e.node_expr.as_ref().is_some_and(|c| c.ignore_order)));
}

// 覆盖:批 R T1（ADR-R1）——VERSION.txt 存在且含 commit SHA（防手改 vendored 文件）
#[test]
fn conf_shacl12_002_version_pinned() {
    let v = std::fs::read_to_string(
        suite_dir()
            .parent()
            .expect("VERSION.txt 在 w3c-shacl12 根")
            .join("VERSION.txt"),
    )
    .expect("VERSION.txt");
    assert!(v.contains("commit:"), "VERSION.txt 必须记录钉死 commit");
    assert!(
        v.matches(|c: char| c.is_ascii_hexdigit()).count() >= 40,
        "VERSION.txt 须含完整 40 位 SHA"
    );
}

// 覆盖:批 R T1（ADR-R1）——豁免台账格式校验（三列齐全、理由 ≥10 字符、test_id 须命中 manifest）
#[test]
fn conf_shacl12_003_exemptions_valid() {
    let exempts = w3c::load_exemptions(&exemptions_path()).expect("台账解析");
    for e in &exempts {
        assert!(
            !e.test_id.is_empty() && !e.category.is_empty() && e.reason.chars().count() >= 10,
            "豁免必须三列齐全且理由 ≥10 字符: {e:?}"
        );
    }
    let entries = w3c::load_manifest(&suite_dir()).expect("manifest 解析");
    let ids: std::collections::HashSet<_> = entries.iter().map(|e| e.id.clone()).collect();
    for e in &exempts {
        assert!(
            ids.contains(&e.test_id),
            "豁免 test_id 未命中 manifest: {}",
            e.test_id
        );
    }
}

// 覆盖:批 R T1（ADR-R1）起步 + **批 S T6（ADR-S6）披露收官转停线**——SHACL 1.2
// 硬门禁：raw ≥ 95.0% + 豁免 == 0（零豁免硬线对齐 RDF 1.2 铁律先例；批 R T6 起
// 实测 309/309、批 S T5 sht:Infer 转计分后 325/325 raw 100%/豁免 0，95% 留 16 条
// 回归余量防套件升级扰动）。门禁判定单源 = w3c::compute_gate 纯函数（变异锁
// conf_shacl12_005 钉边界）。报告产出 docs/ledger/conformance-shacl-1.2.md +
// target/conformance-shacl12.json；台账格式（conf_shacl12_003）与 manifest 解析
// 失败仍会阻断。SPARQL 委托桥注入（sparql/ 26 + sparql/rules 16 条计分面）。
#[test]
#[ignore = "CI 硬门禁：CI 跑 --ignored 触发，any_red panic 阻断；本地跑避免耗时"]
fn conf_shacl12_004_pass_rate_disclosure() {
    // ADR-S6 停线阈值（批 S T6 实测定死）：raw 95.0 留余量（实测 100%）、豁免零硬线
    const RAW_GATE_PCT: f64 = 95.0;
    let entries = w3c::load_manifest(&suite_dir()).expect("manifest 解析");
    let exemptions = w3c::load_exemptions(&exemptions_path()).expect("台账解析");
    let r = w3c::run_suite(
        &entries,
        &exemptions,
        Some(std::sync::Arc::new(common::ShaclSparqlBridge)),
    );

    let raw = r.pass as f64 / r.total.max(1) as f64 * 100.0;
    let adj_denominator = r.total - r.exempted;
    let adj = r.pass as f64 / adj_denominator.max(1) as f64 * 100.0;
    // 门禁判定单源（compute_gate；报告/panic/JSON 全由此派生）
    let gate = w3c::compute_gate(raw, r.exempted);
    let ok = gate.is_pass();

    // 分套件聚合（core/* 与 sparql/* 各并桶；node-expr 三子套件单列）——
    // 逐 entry 实测，豁免只对失败生效（fail-closed）
    let bucket = |suite: &str| -> String {
        if suite.starts_with("core/") {
            "core".to_string()
        } else if suite.starts_with("inference-rules") {
            "inference-rules".to_string()
        } else if suite.starts_with("sparql/") {
            "sparql".to_string()
        } else {
            suite.to_string()
        }
    };
    let mut per_suite: std::collections::BTreeMap<String, (usize, usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let exempt_ids: std::collections::HashSet<_> =
        exemptions.iter().map(|x| x.test_id.clone()).collect();
    for e in &entries {
        if e.skipped.is_some() {
            continue;
        }
        let slot = per_suite.entry(bucket(&e.suite)).or_default();
        slot.0 += 1;
        match w3c::run_entry(e, Some(std::sync::Arc::new(common::ShaclSparqlBridge))) {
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
    report.push_str("# W3C SHACL 1.2 conformance 报告（批 R T1 / ADR-R1 起步；批 S T6 / ADR-S6 转停线：raw≥95.0% + 豁免==0）\n\n");
    report.push_str(
        "vendoring 形态：git fetch --depth 1 钉 commit 拷贝（w3c/data-shapes shacl12-test-suite/，\n",
    );
    report.push_str(
        "PIN b59a977a336fd7e99a1312318923fc2ceaca7ba8（2026-11-28 复钉，VERSION.txt 同记录）。\n",
    );
    report.push_str("范围：顶层 manifest 挂载 core(173) + inference-rules(48) + node-expr(284) + sparql(100) = 605 条计分。\n");
    report
        .push_str("口径：与 1.1 并跑；批 S T6 起转 CI 硬门禁（ADR-S6：raw≥95.0% + 豁免==0）。\n\n");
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
        report.push_str("- 无\n");
    } else {
        for (reason, n) in &r.skipped {
            report.push_str(&format!("- {reason}: {n} 条\n"));
        }
    }
    report.push_str("\n## 失败清单（登记豁免后剩余 fail = 新实现面，批 R T2~T5 落地）\n\n");
    if r.failures.is_empty() {
        report.push_str("- 无\n");
    } else {
        for f in &r.failures {
            report.push_str(&format!("- FAIL {f}\n"));
        }
    }
    // 豁免类别分布（披露制登记，不参与停线计算）
    let mut by_cat: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for x in &exemptions {
        *by_cat.entry(x.category.clone()).or_default() += 1;
    }
    report.push_str("\n## 豁免类别分布（披露制登记，逐条 fail-closed）\n\n");
    report.push_str("| 类别 | 条数 |\n|---|---|\n");
    for (c, n) in &by_cat {
        report.push_str(&format!("| {c} | {n} |\n"));
    }
    report.push_str("\n## 子套件分级评估结论（ADR-R1）\n\n");
    report.push_str(
        "- core：SHACL 1.1 Core 98 超集面基本绿；1.2 新增组件（uniqueValuesFor/subsetOf/\n",
    );
    report
        .push_str("  singleLine/rootClass/memberShape/someValue/minListLength 族等）与注解语义\n");
    report.push_str(
        "  （{| sh:deactivated/severity/message |} 语句级 + reifierShape）按失败清单登记\n",
    );
    report.push_str("  ——T2（注解语义）/T5（新组件）落地面。\n");
    report.push_str(
        "- node-expr/shnex：node expression 求值器（shnex 25 函数族）未实现——T3 落地面。\n",
    );
    report.push_str(
        "- node-expr/shnex-sparql：SPARQL 函数委托通路（71 函数经 SparqlEvaluator 扩展）未实现\n",
    );
    report.push_str("  ——T4 落地面。\n");
    report.push_str(
        "- node-expr/constraints：sh:expression/sh:nodeByExpression 约束位组件未实现——T2/T5。\n",
    );
    report.push_str(
        "- sparql：批 N 已绿面（1.2 与 1.1 重叠 19 文件族）+ 1.2 新增形态按失败清单登记\n",
    );
    report.push_str("  （functions/ 3 条自定义表达式函数 = T4/T6 实测裁决面）。\n");
    report.push_str(
        "- sht:Infer 16 条（sparql/rules/）：SHACL Rules 推理——批 S T5 转计分（ADR-S4/S5）。\n",
    );
    report.push_str("\n## 钉版本\n\n");
    report.push_str("- W3C data-shapes commit: `b59a977a336fd7e99a1312318923fc2ceaca7ba8`\n");
    report.push_str("- vendored 路径：`tests/conformance/w3c-shacl12/`（VERSION.txt 同记录）\n");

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
        "suite": "shacl12",
        "gate": if ok { "PASS" } else { "FAIL" },
        "gate_rule": "raw>=95.0 && exempted==0（批 S T6 / ADR-S6）",
        "raw_gate_pct": RAW_GATE_PCT,
    });

    let ledger_dir = workspace_root().join("docs/ledger");
    std::fs::create_dir_all(&ledger_dir).ok();
    let target_dir = workspace_root().join("target");
    std::fs::create_dir_all(&target_dir).ok();
    std::fs::write(ledger_dir.join("conformance-shacl-1.2.md"), &report).unwrap();
    std::fs::write(
        target_dir.join("conformance-shacl12.json"),
        serde_json::to_string_pretty(&json).unwrap(),
    )
    .unwrap();

    eprintln!(
        "SHACL 1.2 suite: total={} pass={} fail={} exempted={} raw={raw:.1}% adj={adj:.1}% gate={}",
        r.total,
        r.pass,
        r.fail,
        r.exempted,
        if ok { "PASS" } else { "FAIL" }
    );
    for f in &r.failures {
        eprintln!("  FAIL {f}");
    }

    // 硬门禁（CI门禁规则.md §4，批 S T6 / ADR-S6）：raw<95.0% 或 豁免>0 → panic 阻断 CI
    match gate {
        w3c::Gate::Pass => {}
        w3c::Gate::OverExempt => panic!(
            "SHACL 1.2 豁免 {} 条 > 0 停线（零豁免硬线，ADR-S6）——见 docs/ledger/conformance-shacl-1.2.md",
            r.exempted
        ),
        w3c::Gate::FailRaw => panic!(
            "SHACL 1.2 raw 通过率 {raw:.1}% < 95.0% 停线（ADR-S6，pass={} total={}）——见 docs/ledger/conformance-shacl-1.2.md",
            r.pass, r.total
        ),
    }
}

// 覆盖:批 S T6（ADR-S6）门禁判定变异锁（非 --ignored——常规 CI 必跑）：
// compute_gate 边界钉版。红：门禁判定若内联于 --ignored 测试，「门禁删除/
// 阈值放宽」变异可在常规 CI 存活；绿：判定抽纯函数，本测试钉死全部边界。
#[test]
fn conf_shacl12_005_gate_compute_mutation_lock() {
    use w3c::Gate;
    // 豁免边界：1 → OverExempt；0 → 非 OverExempt（零豁免硬线）
    assert_eq!(
        w3c::compute_gate(100.0, 1),
        Gate::OverExempt,
        "豁免 1 条必须 OVER-EXEMPT（零豁免硬线，ADR-S6）"
    );
    assert_ne!(
        w3c::compute_gate(100.0, 0),
        Gate::OverExempt,
        "豁免 0 不得 OVER-EXEMPT"
    );
    // raw 边界：94.9 → FailRaw；95.0（恰阈值）→ Pass
    assert_eq!(
        w3c::compute_gate(94.9, 0),
        Gate::FailRaw,
        "raw 94.9% 必须 FAIL（停线 95.0%）"
    );
    assert_eq!(
        w3c::compute_gate(95.0, 0),
        Gate::Pass,
        "raw 95.0% 恰达阈值须 PASS"
    );
    // 全过 → Pass（当前实测口径：605/605 raw 100%/豁免 0）
    assert!(w3c::compute_gate(100.0, 0).is_pass());
}
