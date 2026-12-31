# `novel-benchmark-p1-3b-v1` 盲测语料与 G3 Kill-Gate 规范说明

本目录承载 **WP-P1-3b（#117）** 的预注册全盲长篇测试套件，独立于既有 `novel-benchmark-p1-v1`（#115 最小门槛回归基线，严禁互相污染）。

## 目录布局

- `preregistration_p1_3b.json`：实验前锁定的 6 项正交硬指标、强基线规格、跨族隔离模型及 MECE 四象限裁决树。
- `cores/bellpact_ext/`（28 章，《长夜铃契·扩卷》）
- `cores/ironharbor/`（28 章，《铁港雾契》）
- `cores/glacier_station/`（28 章，《冰穹七号》）
- `retest_holdout/amber_observatory/`（20 章，单次封存复测折《琥珀天文台》，仅在触发 `FREEZE_P2_FIX_EXTRACTION` 后允许启用一次）
- `probes/p2_dyn_conservation_probe.json`：非阻塞连续 ODE 质量守恒与双阈值触发前瞻探针（`P2-Dyn`）。
- `probes/oag_struct_probe.json`：企业级结构化 `L-Contract` 独立轨道探针（`P_OAG_Struct`）。
- `primary_manifest.sha256` 与 `retest_holdout/retest_manifest.sha256`：LF 规范化 SHA-256 盲封清单。

## 离线校验命令（Step 2 门禁，零付费调用）

- 语料反泄密与字数/重合率审计：`python tools/rena-eval/audit_corpus.py --root tests/fixtures/novel-benchmark-p1-3b-v1`
- 盲封清单 Fail-Closed 校验：`python tools/rena-eval/p1_3b_harness.py --mode verify-only --verify-sha256`
- 本地确定性 `Gold×Rena ON` + 双探针预飞：`python tools/rena-eval/p1_3b_harness.py --mode gold-and-probes --verify-sha256 --rena-bin target/debug/rena.exe`
