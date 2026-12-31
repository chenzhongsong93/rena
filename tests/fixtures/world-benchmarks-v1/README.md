# Rena 世界因果引擎：5 域独立平台验证基准集（`world-benchmarks-v1`）

> **独立底座定位**：本测试集为 Rena ON-HDS 引擎自有平台级黄金基准矩阵，涵盖古典历史、规则解谜、渐进反事实、工业热控与多级供应链 **5 个正交领域**，不依赖任何外部消费方应用；上层业务系统按发布指南单向发起联调。

## 一、反背诵双轨评测法（针对经典文本锚点）

大模型对《三国演义》《神雕侠侣》等经典作品原著有极强记忆。仅测试原著结局只能验证 LLM 背书能力，无法证明 Rena 的真实因果推演价值。本基准在文本领域强制实施**双轨三态评测**：

1. **轨 A · 原著忠实度回放（抽取与模型保真）**：输入切片段落，验证渐进形式化抽提（L0 → L1/L2）与推演器能否无矛盾复现原著关键因果转折与各角色的当下认知盲区。
2. **轨 B · 反事实外力干预（真实能力试金石）**：在关键分岔之前施加一个原著从未发生的外力（如调整增兵部署、烧毁药圃、注入假情报），检验纯 LLM 是否胡乱拉回原著或前后吃书，而 Rena 能否正确重算拓扑、数值临界点与新破局路线。
3. **脱敏同构镜像（剥离预训练记忆偏差）**：将人物、势力、地名、道具全部映射为中立符号实体（保留一模一样的图结构、动力学方程与认知规则），在零词面提示下对比“纯 LLM”与“LLM + Rena”的实测表现。

---

## 二、五域独立基准清单

| 锚点 / 域 | 目录 | 来源与领域范围 | 主攻核心技术难点 | 对应验收测试 |
| --- | --- | --- | --- | --- |
| **域 1：《三国演义·官渡粮道篇》** | `guandu-supply-v1/` | 公版古典军事推演（零版权风险） | 变结构本体动力学（改图边 → 自动重装补给流）、临界断粮相变、多方谍报四值认知隔离 | `guandu_m1_e2e` / `m2_benchmarks_e2e` / `live_arm_a_benchmark` |
| **域 2：《零点档案室》7 变体** | `archive-variants-v1/` | 复用 [rule-horror-v1](../rule-horror-v1/README.md)（`V01`–`V07`） | 耦合 ODE 多角色规划、不可达瓶颈归因、消除顺序/标签敏感 | `planner_tests` / `m2_benchmarks_e2e` |
| **域 3：渐进形式化与白谎认知对照** | `jueqinggu-epistemic-v1/` | 脱敏同构剧本 + 本地挂载 Schema（零版权正文入库） | L0 → L1/L2 渐进编译、白谎认知冲突与非干涉、毒发离散跳变与 `PointwiseCalibratedPolicy` | `compiler_tests` / `m3_jueqinggu_e2e` |
| **域 4：数据中心冷却故障热控（工业物理）** | `datacenter-thermal-v1/` | 原创非叙事网络物理基础设施基准 | 复合量纲代数（`degC/(kilowatt*hour)`）、Belnap `Truth4::Conflict` 传感器冲突、热宕机阈值、Disk RDF 重开与 Tier-2 补丁验证 | `platform_benchmark_suite` |
| **域 5：多级供应链断航重路由（企业物流）** | `supply-chain-bullwhip-v1/` | 原创非叙事多级仓库运力流基准 | 双边图流重配、断航 `StockoutCrisis` 阈值、`BottleneckCore` 航空许可瓶颈证明、多租户 HMAC ACL 与无序策略 | `platform_benchmark_suite` |

---

## 二B、四大文字叙事声明式端到端基准（`rena-narrative-world/1`，#82 新增）

除上述 5 域内核基准外，面向真实统一服务端 `rena serve`（HTTP + MCP）的黑盒实战测试额外覆盖以下 3 个原生 `rena-narrative-world/1` 剧本基准（连同《官渡》《绝情谷》长程连载共同构成四大文字叙事验收闭环）：

| 叙事体裁 | 目录 | 核心黑盒测试点 | 对应统一服务端测试 |
| --- | --- | --- | --- |
| **剧本杀（《钟楼迷案》）** | `jubensha-mystery-v1/` | 多玩家严格私聊视图隔离、搜证共享与 `FabricateAlibi` 对抗、自动汇聚 Belnap `Truth4::Conflict`、反吃书审计与指认 | `narrative_four_genres_e2e` |
| **密室逃脱（《潜艇气闸室》）** | `escape-room-v1/` | 锁具解锁链、物品合成（`CombineItems`）、氧气倒计时 ODE、左脑可解性证明与反锁钥匙 `BottleneckCore` 软锁归因 | `narrative_four_genres_e2e` |
| **游戏多线剧情（《星港阵营》）** | `rpg-quest-branch-v1/` | NPC 记忆、分段好感度 ODE 漂移、数值域交易（`NumericDomainSpec`）、多结局证明与存档回溯冷重启 | `narrative_four_genres_e2e` |

---

## 三、四臂对照与报告硬纪律

每次运行基准必须按以下四组同一题目、同初态、同 Token 预算独立对照并落盘原始请求/响应与校验日志：

1. **Arm A · 纯 LLM 直接推演基线**：仅把自然语言规则与初态给外部 LLM（如 DeepSeek），不使用 Rena，回放检验其实际违约率与逻辑吃书率。
2. **Arm B · 传统规则/无动力学基线**：关闭连续反馈或视角隔离，验证是否产生“不切实际的乐观方案”。
3. **Arm C · LLM（右脑）+ Rena ON-HDS（左脑规划+变结构动力学+四值认知）**：核心验证对象。
4. **Arm D · 替代策略/神经 System One 对照**（M2 起用于验证 `UtilityLookaheadPolicy` 的 100% 顺序不变性；M3 并行子轨用于评估置换不变神经打分器）。

---

## 四、机读预检

```powershell
node tests/fixtures/world-benchmarks-v1/validate.mjs
```
