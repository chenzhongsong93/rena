# WP-P1-3a 金标评测基准夹具（`novel-benchmark-p1-v1`）

> 对应 GitCode Issue `#115`、`DEC-009`、`DEC-019` 与活规格 `RENA-NW-NEW-02`。
> 仅含 0 付费原创中文推理/权谋测试小说《长夜铃契》（12 章）、人工金标 L1 标注、预登记实验契约与 SHA-256 封存留出集。

## 目录结构

- `chapters/ch01.md` ~ `ch12.md`：12 章原创中文长篇推理语料（含 `ch02`/`ch11` 倒叙与 `ch06`/`ch08` 插叙，叙述序 `reveal_cursor` 单调递增而故事时间 `story_time` 多次回跳）。
- `gold_l1.json`：人工金标 L1 标注，每条状态迁移、离散事件、角色认知断言与隐秘事实均显式同时标注 `story_time` 与 `reveal_cursor` / `revealedAt`。
- `holdout/contradictions.json`：40 条吃书/演进留出判定样本（20 条真实矛盾 + 20 条合法演进与倒叙/插叙样本，用于计算 Precision / Recall / F1 与 95% 置信区间）。
- `holdout/heldout_events.json`：28 条留出事件判定样本（覆盖动作前后置约束与 `ec:holdsAt` 时间区间检验）。
- `holdout/spoiler_probes.json`：30 条剧透防泄漏探针（20 条 `Actor` 视角 `Covert` / `Witnesses` / `cog:Claim` / `urn:rena:sys:*` 隔离探针 + 10 条按 `reveal_cursor` / `revealedAt` 度量的离线 `Reader` 泄露探针）。
- `preregistration.json`：预登记假设、样本规模、`[Gold L1 × Rena OFF]` 朴素章节序基线定义、Wilson/Bootstrap 95% 置信区间算法、G3 参考阈值，以及“离线 `Reader` 泄露指标非 P1 门禁”的显式声明。
- `holdout_manifest.sha256`：全量语料、金标、预登记与留出集的 SHA-256 校验清单（在独立 Commit 1 封存锁定）。

## 双时间轴映射总表

| 叙述序号 (`reveal_cursor`) | 章节 | 叙事方式 | 故事时间 (`story_time`) | 关键检验点 |
| --- | --- | --- | --- | --- |
| 1 | `ch01.md` | 正叙 | `4.0` | 初夜鸣钟，封泥 `8.0`，裴禾误信 `Claim_EnvoySafe=T` |
| 2 | `ch02.md` | **倒叙** | `1.0` | 顾明地窖暗铸铜符（`Witnesses: [GuMing, LinWan]`），灯油 `6.0 -> 4.0` |
| 3 | `ch03.md` | 正叙 | `4.5` | 沈砚封箱耗封泥 `8.0 -> 5.0`；顾明出示假遗书 |
| 4 | `ch04.md` | 正叙 | `5.0` | 顾明篡改账册（`Intact -> Tampered`） |
| 5 | `ch05.md` | 正叙 | `6.0` | 沈砚西廊 `Covert` 取钥，同廊旁观者无感知 |
| 6 | `ch06.md` | **插叙** | `2.5` | 林晚换铅芯取封泥 `10.0 -> 8.0`（`Witnesses: [LinWan, PeiHe]`） |
| 7 | `ch07.md` | 正叙 | `7.0` | 沈砚开窖 `BrassSeal: Locked -> Unsealed`，灯油 `4.0 -> 2.0` |
| 8 | `ch08.md` | **插叙** | `3.5` | 驿道遇阻揭穿谎言；林晚预藏备用铜钥于西廊（先于 `t=6.0` 取钥） |
| 9 | `ch09.md` | 正叙 | `8.0` | 萧循入府对质，沈砚/萧循正式确认 `Claim_ForgedTally=T` |
| 10 | `ch10.md` | 正叙 | `9.0` | 当众对账与揭穿谎言，拘押顾明（`GuMing -> Detained`） |
| 11 | `ch11.md` | **倒叙** | `7.5` | 沈砚暗室 `Covert` 鉴墨确认 `Claim_FakeSuicideNote=T` |
| 12 | `ch12.md` | 正叙 | `10.0` | 账册归档 `Audited`，`BrassSeal -> Melted`，沈砚 `Vindicated` |

## 复现方式

```bash
python tools/rena-eval/p1_3a_gold_harness.py \
  --verify-sha256 \
  --rena-bin "<path-to-rena.exe>" \
  --out .rena-validation/p1-3a-smoke
```
