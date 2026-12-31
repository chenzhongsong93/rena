# ON-HDS v2 原生动力学仿真与离线 XMILE 1.0 桥接（v0.10.5）

> **v0.10.4 架构退役公告（`WP-P3-3` / `DEC-006 ③` & `DEC-018`）**：
> 自 **`v0.10.4`** 起，旧版独立 **PySD 计算执行器**（`infra/docker/sd-executor.Dockerfile`、`rena_sd.executor_service`）、`--sd-worker-*` 参数族、`scripts/ch-sd-e2e.py` / `scripts/cg-sd-e2e.py`、兼容路由 **`/dataset/{ds}/sd/*`**（现统一返回 **`404 Not Found`**）以及旧交互页 **`/ui/assets/world/*`**（现返回 **`410 Gone`**）**已全面退役并移除**。

连续系统动力学仿真与因果推演现统一收敛至单进程 Rust 原生 **ON-HDS v2** 内核与离线 XMILE 格式桥接：

## 一、在线动力学仿真与因果分支（替代原 `/sd/*`）

- **原生求解器（`crates/rena-dynamics-ode`）**：内置 **RK4 / 自适应 RK45** 连续时间积分（无需外部 Python 进程；参考模型 [灵力池模型 `mana.ttl`](../../../tools/rena-sd/examples/mana.ttl) 与 [封闭转移模型 `transfer.ttl`](../../../tools/rena-sd/examples/transfer.ttl) 在 `t=20` 解析解 `56.7667641618` 下 RK4 误差 `< 1e-6`）；
- **统一 API 与 MCP 入口**：通过 `POST /v1/api/causal/v1/datasets/{ds}/branches` 初始化世界分支后，使用 `rehearse`、`step`、`plan`、`mutate` 与统一 `/mcp` 的 `world_rehearse` / `world_commit` / `world_plan` 直接完成离散动作与连续存量的联合演化，详见 [ON-HDS 世界因果引擎指南](../world-causal-engine.md) 与 [API 参考 §0A](../api-reference.md)；
- **ActionType 仿真刻面（`rena:simulationFacet`）**：通过 `--actions-file` 声明 `rena:simulationFacet`（`rena:simParam` / `rena:simEffect` / `rena:visibility` 等），将业务动作同时接入事务性 `/action` 与 ON-HDS 仿真推理（详见 [oag-tools-action 教程](./oag-tools-action.md)）；
- **Web 控制台工作台**：打开同源 `/ui` 后切换至 **`#panel=workbench`**（第 6 面板），即可在浏览器内可视化的查看分支图谱、提案审批与因果演进，不再依赖 `/ui/assets/world/*`（已返回 `410 Gone`）。

## 二、离线 `tools/rena-sd`：纯 Python 3.11+ 标准库 XMILE 1.0 格式桥接

`tools/rena-sd` 已收缩为零第三方依赖（**无 `pysd`、无网络请求、无 Rust 进程依赖**）的纯 Python 3.11+ 标准库离线 CLI，仅用于传统系统动力学 `scalar-1` 绑定校验（`validate`）与 XMILE 1.0 导出（`export`）：

```powershell
# 安装离线格式桥接工具（纯 Python 3.11+ 标准库）
python -m pip install ./tools/rena-sd

# 校验 SPARQL Results JSON 绑定并导出 XMILE 1.0（.xmile）
python -m rena_sd validate --bindings bindings.json --model urn:rena:sd:example:mana-v1
python -m rena_sd export --bindings bindings.json --model urn:rena:sd:example:mana-v1 --output model.xmile --start 0 --stop 20 --dt 0.25 --saveper 1
```

完整说明与单元测试方式见 [tools/rena-sd/README.md](../../../tools/rena-sd/README.md)；运维与容器变更详见 [部署指南](../deployment.md) 与 [运维手册](../operations.md)。
