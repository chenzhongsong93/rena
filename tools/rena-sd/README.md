# rena-sd：离线 `scalar-1` 系统动力学校验与 XMILE 1.0 格式桥

自 `WP-P3-3`（`DEC-006 ③` & `DEC-018`）起，原 PySD 在线执行器、`fuseki/src/sd` 与 `rena-sd run` 链路已正式退场；连续系统动力学仿真统一由原生 Rust `ON-HDS` 内核（`crates/rena-dynamics-ode`：`mana` `t=20` 解析解 `56.7667641618` 下 RK4 误差 `< 1e-6`，显著优于旧 Euler `~0.17`）承载。

本工具收缩为**零 `pysd` 依赖（纯 Python 标准库）的离线格式桥**，仅用于 `scalar-1`（见 [profiles/scalar-1.ttl](profiles/scalar-1.ttl) 与示例 [examples/mana.ttl](examples/mana.ttl)）的离线绑定校验（`validate`）与 XMILE 1.0 导入导出格式转换（`export`）。

## 安装与环境

仅依赖 Python 3.11+ 标准库（无需 `pysd`、无网络请求、无 Rust 核心依赖）：

```powershell
python -m pip install ./tools/rena-sd
```

## 离线校验与导出

`--bindings` 接受 SPARQL Results JSON 绑定文件：

```powershell
python -m rena_sd validate --bindings bindings.json --model urn:rena:sd:example:mana-v1
python -m rena_sd export --bindings bindings.json --model urn:rena:sd:example:mana-v1 --output model.xmile --start 0 --stop 20 --dt 0.25 --saveper 1
```

## 离线单测验证

```powershell
$env:PYTHONPATH = 'tools/rena-sd;tools/rena-sd/tests'
python -m unittest discover -s tools/rena-sd/tests
```
