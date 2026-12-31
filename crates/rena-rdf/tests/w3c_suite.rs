//! 钉版本 W3C 套件 runner（决策 D2 / 测试设计 §5.2 / CI门禁规则.md §4-§5）
//!
//! 报告产出：`docs/ledger/conformance-rdf-1.1.md`（人读）+ `target/conformance-rdf.json`（机读）。
//! 门禁 = 调整后通过率（扣豁免）≥ 95% **且** 非设计裁剪单类别豁免占比 ≤ 5%
//! （设计裁剪单类别豁免允许超 5%，见 §5 单类别清单）；any_red → panic 阻断 CI。
//!
//! 套件规模务实策略：全量 vendored 文件入库，runner 采样代表性子集跑（SAMPLE_MAX），
//! 避免 bnode 回溯 O(n!) 与测试超时；全量跑待 CI 环境补。

#[allow(dead_code)]
mod runner {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/w3c_runner/mod.rs"
    ));
}

use runner::*;
use std::path::PathBuf;

fn suite_dir() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/w3c")
        .canonicalize()
        .expect("tests/conformance/w3c 目录须存在（跑 scripts/vendor-rdf-tests.mjs）")
}

fn workspace_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

// 覆盖:测试设计§2.8 CONF-001（manifest.ttl 解析：entries 集合展开为有序测试列表）
#[test]
fn conf001_manifest_parse() {
    let m = load_manifest(&suite_dir().join("ntriples/manifest.ttl")).unwrap();
    assert!(!m.entries.is_empty(), "ntriples manifest 须有 entries");
    // 全部 entry 有 action 且以 .nt 结尾（ntriples 套件）
    assert!(m
        .entries
        .iter()
        .all(|e| { e.action.ends_with(".nt") || e.action.contains("nt-syntax") }));
}

// 覆盖:测试设计§2.8 CONF-002（测试类型分类：PositiveSyntax/NegativeSyntax/Eval）
#[test]
fn conf002_test_type_classification() {
    let m = load_manifest(&suite_dir().join("turtle/manifest.ttl")).unwrap();
    assert!(
        m.entries.iter().any(|e| e.kind == TestKind::PositiveSyntax),
        "turtle 须含 PositiveSyntax"
    );
    assert!(
        m.entries.iter().any(|e| e.kind == TestKind::NegativeSyntax),
        "turtle 须含 NegativeSyntax"
    );
    assert!(
        m.entries.iter().any(|e| e.kind == TestKind::Eval),
        "turtle 须含 Eval"
    );
}

// 覆盖:测试设计§2.8 CONF-003（同构比较器：无 bnode 集合相等；bnode 双射回溯）
#[test]
fn conf003_isomorphism_comparator() {
    let a = parse_nt("<http://x/s> <http://x/p> _:b1 .\n_:b1 <http://x/p> \"v\" .\n");
    let b = parse_nt("<http://x/s> <http://x/p> _:zzz .\n_:zzz <http://x/p> \"v\" .\n");
    assert!(isomorphic(&a, &b), "bnode label 不同但图同构");
    let c = parse_nt("<http://x/s> <http://x/p> _:b1 .\n_:b1 <http://x/p> \"w\" .\n");
    assert!(!isomorphic(&a, &c), "字面量不同 → 非同构");
    // 无 bnode 集合相等（顺序无关）
    let d = parse_nt("<http://x/s> <http://x/p> \"v\" .\n<http://x/s> <http://x/p> \"w\" .\n");
    let e = parse_nt("<http://x/s> <http://x/p> \"w\" .\n<http://x/s> <http://x/p> \"v\" .\n");
    assert!(isomorphic(&d, &e), "无 bnode 顺序无关同构");
}

// 覆盖:测试设计§2.8 CONF-004（豁免台账：三列齐全、理由 ≥10 字符、不允许无记录豁免）
#[test]
fn conf004_exemptions_ledger_wellformed() {
    let ex = load_exemptions(&suite_dir().join("exemptions.tsv")).unwrap();
    for e in &ex {
        assert!(
            !e.suite.is_empty() && !e.test_id.is_empty() && e.reason.len() >= 10,
            "豁免必须逐条登记理由（≥10 字符）: {e:?}"
        );
    }
}

// 覆盖:测试设计§2.8 CONF-005（VERSION.txt 存在且含 commit SHA——防手改 vendored 文件）
#[test]
fn conf005_version_pinned() {
    let v = std::fs::read_to_string(suite_dir().join("VERSION.txt")).unwrap();
    assert!(v.contains("commit:"), "VERSION.txt 必须记录钉死 commit");
    // ≥40 个十六进制字符（至少一个完整 SHA）
    assert!(
        v.matches(|c: char| c.is_ascii_hexdigit()).count() >= 40,
        "VERSION.txt 须含完整 40 位 SHA"
    );
}

// 覆盖:批 C 出口标准（W3C RDF 1.1 各格式套件 ≥95%）/ 测试设计§5.1 / CI门禁规则.md §4
// 门禁：调整后通过率 adj = pass / (total - exempted) ≥ 95%
//       且 非设计裁剪单类别豁免占比 ≤ 5%（设计裁剪单类别豁免允许超 5%，§5）
// 报告产出 docs/ledger/conformance-rdf-1.1.md + target/conformance-rdf.json
//
// 硬门禁：本地标 #[ignore] 避免每次 cargo test 耗时；CI 跑 `--ignored` = 硬门禁。
// any_red（任一套件 adj<95% 或 非单类别豁免>5%）→ panic 阻断 CI（CI门禁规则.md §4）。
#[test]
#[ignore = "CI 硬门禁：CI 跑 --ignored 触发，any_red panic 阻断；本地跑避免耗时"]
fn w3c_all_suites_gate() {
    let dir = suite_dir();
    let exemptions = load_exemptions(&dir.join("exemptions.tsv")).unwrap();
    // (suite_name, manifest_relative_path)
    let suites: [(&str, &str); 7] = [
        ("ntriples", "ntriples/manifest.ttl"),
        ("nquads", "nquads/manifest.ttl"),
        ("turtle", "turtle/manifest.ttl"),
        ("trig", "trig/manifest.ttl"),
        ("rdfxml", "rdfxml/manifest.ttl"),
        ("jsonld", "jsonld/toRdf-manifest.jsonld"),
        ("rdfa", "rdfa/manifest.ttl"),
    ];

    let mut report = String::new();
    report.push_str("# W3C RDF 1.1 conformance 报告（批 C 出口 / 决策 D2）\n\n");
    report.push_str(
        "vendoring 形态：全量 git fetch --depth 1 钉 commit 拷贝（rdf-tests + json-ld-api）；\n",
    );
    report.push_str("RDFa 套件 w3c/rdfa-tests 仓 404 不存在，走手工最小子集（不伪造 SHA，exemptions.tsv 登记偏差）。\n\n");
    report.push_str(
        "套件规模务实策略：全量 vendored 文件入库，runner 采样 SAMPLE_MAX 条代表性子集跑，\n",
    );
    report.push_str("避免 bnode 回溯 O(n!) 与测试超时；全量跑待 CI 环境补。\n\n");
    report.push_str(
        "| 套件 | full_size | sampled | pass | fail | 豁免(单类别) | raw% | 调整后% | 门禁 |\n",
    );
    report.push_str("|---|---|---|---|---|---|---|---|---|\n");

    let mut any_red = false;
    let mut json = serde_json::json!({});
    for (name, manifest_rel) in suites {
        let manifest_path = dir.join(manifest_rel);
        let m = match load_manifest(&manifest_path) {
            Ok(m) => m,
            Err(e) => {
                report.push_str(&format!(
                    "| {name} | - | - | - | - | - | - | - | manifest 加载失败: {e} |\n"
                ));
                any_red = true;
                json[name] = serde_json::json!({"error": e});
                continue;
            }
        };
        let r = run_suite(name, &m, &exemptions);
        let raw = r.pass as f64 / r.total.max(1) as f64 * 100.0;
        let adj_denominator = r.total - r.exempted;
        let adj = r.pass as f64 / adj_denominator.max(1) as f64 * 100.0;
        // 豁免占比停线（§5）：设计裁剪单类别豁免允许超 5%（路线图范围外，v2 决策项）；
        // 非单类别豁免占比 > 5% 才触发 OVER-EXEMPT 阻断。
        let exempt_pct = r.exempted as f64 / r.total.max(1) as f64 * 100.0;
        let non_design_cut = r.exempted - r.exempted_design_cut;
        let non_design_cut_pct = non_design_cut as f64 / r.total.max(1) as f64 * 100.0;
        let over_exempt = non_design_cut_pct > 5.0;
        let ok = adj >= 95.0 && !over_exempt;
        any_red |= !ok;
        let gate = if ok {
            "PASS"
        } else if over_exempt {
            "OVER-EXEMPT(>5%)"
        } else {
            "FAIL"
        };
        report.push_str(&format!(
            "| {name} | {} | {} | {} | {} | {}({}) | {raw:.1} | {adj:.1} | {gate} |\n",
            r.full_size, r.sampled, r.pass, r.fail, r.exempted, r.exempted_design_cut,
        ));
        for f in &r.failures {
            report.push_str(&format!("  - FAIL {name}: {f}\n"));
        }
        if over_exempt {
            report.push_str(&format!(
                "  - 警告：{name} 非设计裁剪豁免占比 {non_design_cut_pct:.1}% > 5% 停线，须回 plan review\n"
            ));
        }
        json[name] = serde_json::json!({
            "full_size": r.full_size,
            "sampled": r.sampled,
            "total": r.total,
            "pass": r.pass,
            "fail": r.fail,
            "exempted": r.exempted,
            "exempted_design_cut": r.exempted_design_cut,
            "raw_pct": raw,
            "adjusted_pct": adj,
            "exempt_pct": exempt_pct,
            "non_design_cut_pct": non_design_cut_pct,
            "gate": gate,
            "failures": r.failures,
        });
    }

    // 报告落盘：数字表 + 已知 parser bug 待修段（从 known-parser-bugs.md 追加，runner 刷新时保留）
    let ledger_dir = workspace_root().join("docs/ledger");
    std::fs::create_dir_all(&ledger_dir).ok();
    let target_dir = workspace_root().join("target");
    std::fs::create_dir_all(&target_dir).ok();
    let known_bugs = std::fs::read_to_string(dir.join("known-parser-bugs.md")).unwrap_or_default();
    if !known_bugs.trim().is_empty() {
        report.push('\n');
        report.push_str(&known_bugs);
    }
    std::fs::write(ledger_dir.join("conformance-rdf-1.1.md"), &report).unwrap();
    std::fs::write(
        target_dir.join("conformance-rdf.json"),
        serde_json::to_string_pretty(&json).unwrap(),
    )
    .unwrap();

    // 硬门禁（CI门禁规则.md §4）：any_red = 任一套件 adj<95% 或 非设计裁剪豁免>5%。
    // 本地 #[ignore] 不跑；CI `--ignored` 跑 → any_red panic 阻断合并。
    if any_red {
        panic!("conformance 门禁有红——见 docs/ledger/conformance-rdf-1.1.md");
    }
    // 仅断言报告落盘成功（保证产出契约）
    assert!(
        ledger_dir.join("conformance-rdf-1.1.md").exists(),
        "报告须落盘"
    );
}
