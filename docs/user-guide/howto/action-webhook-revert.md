# Action 行为层：webhook 通知 / revert 撤销 / 批量提交

> 适用版本：**v0.10.5**。前提：`--actions-file` 装载 ActionType（见 [oag-tools-action 教程](oag-tools-action.md)）。

## webhook：Action 副作用通知

ActionType 声明 `rena:webhook <url>` 后，commit 成功即异步 POST 回执到该 url：

```turtle
<https://ex.dev/action/UpdateWordCount>
    a rena:ActionType ;
    rena:version 1 ;
    rena:webhook <http://127.0.0.1:3299/hooks/rena> ;
    ...
```

- 回执体：`{"execId": "...", "status": "Committed", "editsApplied": 3}`。
- **投递失败绝不回滚已提交事务**；投递结果回写审计图（`<<exec rena:webhook url>> rena:webhookStatus "ok"|"error:…"`，可查询）。
- 出站白名单 `--action-webhook-allowed-host <HOST>`（缺省 loopback-only；SSRF fail-closed）；超时 5s + 1 次重试；未配置 sink 时投递记审计 `error: no_sink_configured`（可观测不静默）。

## revert：撤销一次已提交 Action

```bash
curl -X POST 'http://127.0.0.1:3030/dataset/default/action/revert?exec=urn:rena:action:exec/...'
# → 200 {"reverted": true, "execId": "...", "newExecId": "..."}
```

- 依据 = 审计图自足回放（before/after 编辑记录）；**链一致性校验**：若该 Action 的写入已被后续写覆盖，409 + 冲突清单（不盲回滚）。
- revert 自身是一次新提交（入审计，`rena:reverts <原 exec>` 链可追溯）。

## batch：批量提交

```bash
curl -X POST 'http://127.0.0.1:3030/dataset/default/action/batch' \
  -H 'Content-Type: application/json' \
  --data-binary '[{"actionType":"WriteVal","params":{"s":{"@id":"https://ex.dev/o1"},"v":1}},{"actionType":"WriteVal","params":{"s":{"@id":"https://ex.dev/o2"},"v":2}}]'
# → 200 {"receipts":[{"status":"Committed",...},{"status":"Committed",...}]}
```

- 原子粒度 = 单 action（逐条独立事务）；`failFast` 缺省 false（首错续跑），true = 首错即停（后续标 NotAttempted）。

## Function 版本钉版

同名 Function 可注册多版本（(IRI, version) 双键）；提交 `?version=N` 钉版——钉旧版且非最新 → 409 `functionVersionConflict`；缺省 = 最新版。审计记录实际执行版本。

## Action 级权限（ACL）

`--acl-file` 规则语法扩展：`user=ds@ActionLocalName,w`——声明了 action 级规则的用户提交该 Action 须命中含写权的规则；无任何 action 级规则时保持 op 档语义（零退化）。

## 验证

```bash
# 提交后 revert，数据面查询应回到提交前
curl -X POST 'http://127.0.0.1:3030/dataset/default/action/WriteVal' -H 'Content-Type: application/json' \
  --data-binary '{"params": {"s": {"@id": "https://ex.dev/o1"}, "v": 42}}'
# → 200 {"status":"Committed","exec_id":"urn:rena:action:exec/...", ...}
curl -X POST 'http://127.0.0.1:3030/dataset/default/action/revert?exec=<上一步 exec_id>'
# → 200 {"reverted": true}
```

## 边界

- scenario 多级分叉树 / webhook 持久重试队列 / 递归 revert 链 = 原文外（需求驱动）。
- revert 不做 webhook 投递（合成 RevertAction 无声明面）。
