# 游戏多线剧情场景基准：`rpg-quest-branch-v1`（《星港阵营抉择》）

本基准使用 `rena-narrative-world/1` 声明式描述带 NPC 记忆、阵营好感耦合动力学与离散交易的多结局 RPG 任务分支：

1. **连续好感度分段漂移 ODE + NPC 记忆**：`GuildSteward` 好感度低于 `65.0 rep` 时随时间以 `-2.0 rep/day` 衰减（长期忽视将触发 `guild_hostile_ending`）；赞助贸易后跨越 `65.0 rep` 转为 `+5.0 rep/day` 正反馈并触发 `guild_alliance_ending`（`status = Allied`），同时记录 `HeroSponsoredGuild` 记忆。
2. **离散数值域交易动作（`SponsorGuildTrade`）**：基于 `NumericDomainSpec` 仅枚举 `[20.0, 40.0]` coin，按 `-1.0` / `+0.5` 系数同步更新 `Hero.gold` 与 `GuildSteward.reputation`。
3. **多结局分支与存档回溯**：一条支线通过商业合作结盟商会，另一条支线潜入获取 `CharterSecret` 并交付 `RebelCaptain` 开启反抗军结盟结局；原始 `main` 存档点在分支分叉与服务冷重启后保持字节级完好。
