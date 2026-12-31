# 密室逃脱场景基准：`escape-room-v1`（《潜艇气闸室倒计时》）

本基准使用 `rena-narrative-world/1` 声明式描述需要多步协作与物品合成的密室逃脱关卡：

1. **多房间锁具解锁链与合成链**：`Engineer` 须经 `EngineHatch` 前往 `EngineRoom` 拾取 `OverrideCard` 与 `FuseCoreA`，返回解开 `ControlHatch` 进入 `ControlDeck` 拾取 `FuseCoreB`，执行 `CombineItems` 合成 `MasterFuse` 并解锁逃生舱门 `PodHatch`。
2. **连续倒计时 ODE（`OxygenTimer`）**：氧气按 `20.0 pct/min` 持续消耗并在 `t = 5.0 min` 精确触发 `oxygen_depleted`。
3. **自动通关证明 vs 软锁死局归因**：左脑 `plan` 可在氧气耗尽前搜出 `FeasibleWitnesses` 完整逃生路径；一旦把 `OverrideCard` 反锁在 `ControlDeck` 门内，`BottleneckCore` 立即精准归因 `door_locked:esc:ControlHatch` 与 `softlock:key_unreachable`。
