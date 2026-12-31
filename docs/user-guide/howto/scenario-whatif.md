# scenario 假设分析（CoW 分叉 + 三方合并）

> 适用版本：**v0.10.5**（Compat 兼容维护态）。前提：disk 引擎（`MemoryDataset` 无快照钉扎面 → 创建返回 501）。
>
> **v0.10.4 废弃与迁移提示**：旧 `/dataset/{ds}/scenario*` 系列接口已进入兼容性废弃阶段（响应携带标准 `Deprecation: true`、`Link: </v1/api/causal/v1/datasets/{ds}/branches>; rel="successor-version"` 与 `X-Rena-Deprecated` 响应头，兼容功能暂保留但不再新增特性）。新项目请优先迁移至原生 **`causal/v1/branches`**（27 个 HTTP 操作 + 8 态持久化提案流 + 三视角投影 + 确定性 GC）与统一 `/mcp` 7 枚黄金原语，或在 Web 控制台 `/ui#panel=workbench` 使用可视化分支工作台。
>
> 契约说明：支持基于有效视图 `E = (B − D) ∪ A` 的显式遮蔽、pin 生命周期管理、冲突保守检测与三方合并；相关契约详见 [ON-HDS 世界因果引擎指南](../world-causal-engine.md) 与 [API 参考 §0A / §6F](../api-reference.md#6f-action-行为层scenario-假设分析与联邦查询)。

scenario = 「假设世界」分叉：主图不动，假设写入独立命名图；查询时按需叠加，评估后合并回主图（或丢弃）。典型场景 = 剧情推演/方案试算（例如剧情线或方案假设）。

## 逐步实操

1. 创建 scenario（钉扎分叉点快照，记录 fork txid）：

```bash
curl -X POST 'http://127.0.0.1:3030/dataset/default/scenario?name=urn:sc:plan-b'
# → 201 {"scenario":"urn:sc:plan-b","forkTxid":N,"pinTicket":M}
```

2. 写假设（走既有命名图 GSP/UPDATE 通路，图名 = scenario IRI）：

```bash
curl -X POST 'http://127.0.0.1:3030/dataset/default/data?graph=urn:sc:plan-b' \
  -H 'Content-Type: text/turtle' \
  --data-binary '@prefix ex: <http://e/> . ex:plan-b ex:status "active" .'
# → 200/201
```

3. 有效视图：`GET /dataset/{ds}/scenario?name=urn:sc:plan-b`返回Turtle；EC消费者为`GET /dataset/{ds}/ec/intervals?scenario=urn:sc:plan-b`。两者消费E=(B−D)∪A：B为fork基线，A为scenario新增图，D为创建响应中的deleteGraph。fork后主图变化不可见；A/D取同一当前快照。

要遮蔽基线三元组，将原三元组写入deleteGraph；从该图删去可撤销遮蔽。只从A删除新增不会删除B。创建时可用`baseGraph`选择命名基线、`deleteGraph`显式指定删除图；三图必须互异，A/D创建时为空。普通`GRAPH <A>`仍只查新增图，不自动查E。

4. 合并回主图（三方合并：fork 基线 / 主图当前 / scenario）：

```bash
curl -X POST 'http://127.0.0.1:3030/dataset/default/scenario/merge' \
  -H 'Content-Type: application/json' \
  --data-binary '{"name": "urn:sc:plan-b"}'
# → 200 {"merged": true, "appliedAdds": N, "appliedDels": M}
# 保守quad/字段冲突 → 409 + 冲突清单
```

5. 释放（丢弃假设或合并后清理）：

```bash
curl -X DELETE 'http://127.0.0.1:3030/dataset/default/scenario?name=urn:sc:plan-b'
# → 200，包含 "released": true 和 "graphsRetained": true
```

## 语义边界

- fork版本取pin票内同源坐标；有效读和三方合并都使用E。只新增不得删除未修改基线。
- 同名create返回409且不额外保留pin；首次成功merge后为Merged，重复merge200且adds/dels为0。进一步假设请新建scenario。
- 冲突判定保留quad保守面，并拒绝同(s,p)双侧不同对象集修改；部分可人工合并的多值改动也可能返回409。
- DELETE保留A/D图数据且不撤销已合并结果；重建同名若补丁图非空则409，需明确清图或选择新名。
- GET/EC需要Read，create/delete/merge需要Write；同dataset内图名不是独立租户ACL。
- EC请求不能同时带graph和scenario；实际执行有数量、墙钟和取消护栏。
- scenario 注册表为进程内（钉扎票重启即失）——跨重启持久化归需求驱动。

## 验证

见「逐步实操」各步「→」断言。
