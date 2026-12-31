# 剧本杀场景基准：`jubensha-mystery-v1`（《钟楼迷案》）

本基准使用通用叙事契约 `rena-narrative-world/1` 声明式建模四人剧本杀局面，用于端到端黑盒检验：

1. **严格私聊视角非干涉隔离**：`Detective`、`Doctor`、`Heiress` 与 `Butler` 仅可见各自私有认知账本中的 `Observed / Belief / Report`，`cog:worldTruth` 绝不泄露给任意玩家。
2. **搜证共享与凶手伪证对抗**：`Doctor` 共享 `PoisonVialInStudy` 真相，而 `Butler` 通过自定义 `FabricateAlibi` 注入相反口径，审计可精确拦阻泄密及与真相矛盾的陈述。
3. **自动触发 Belnap `Truth4::Conflict`（`"C"`）**：当 `Detective` 拿到 `ClockKey` 进入锁闭的 `ClockRoom` 实地查证 `ButlerAlibiFalse`（`"T"`）后，系统自动聚合并暴露 `"F" | "T" = Conflict`。
4. **可解性证明与终局指认**：规划器可在清洁分支自动规划至 `claim(jb:Detective, jb:PoisonVialInStudy) == T`，并通过 `AccuseSuspect` 推进至指认状态。
