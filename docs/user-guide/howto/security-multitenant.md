# 装配多租户与安全面（认证/ACL/TLS/限流/多库配额）

> 结果预览：从「一条 `--auth` 明文跑开发」起步，升级到生产形态——argon2id
> 哈希凭证文件（支持两段、三段与 `v0.10.4` 4/5 段主体声明）、`--auth-principal` + `DEC-016` 三层 MCP 档案裁剪、per-dataset ACL（r/rw/rwa 三档、
> 未匹配即拒）、HTTPS 直听（rustls/ring）、双层限流（429 + Retry-After），
> 再配上多库动态建删、`--max-datasets` 与 ON-HDS 因果分支配额/GC——一套组合拳把单进程 rena
> 变成多租户共享实例。
> 适用版本：**v0.10.5**。
> 深入链接：[api-reference §0/§6](../api-reference.md)
> · [configuration.md 安全段](../configuration.md#认证与安全)
> · [deployment.md 场景三](../deployment.md#场景三带安全面生产auth-file--acl--tls--限流)
> · [RFC 7617（Basic 认证）](https://www.rfc-editor.org/rfc/rfc7617)。

## 你将构建/达成

- 两租户最小拓扑：default 租户管理员 `ops` + `acme` 租户的 `alice`
  （project-a 读写）与 `bob`（public 只读）；
- argon2id PHC 哈希生成方法与 `auth.txt` / `acl.txt` 两份配置文件；
- TLS + 限流的完整 serve 启动命令；
- 多库生命周期：动态建库（`rena-mem`/`rena-disk`）→ 按库授权访问 → 删库
  （数据保留语义）→ `--max-datasets` 配额触顶 429；
- 401 / 403 / 429 三类拒绝的精确触发与区分方法。

## 前置

- rena **v0.10.5**（示例 `rena serve --port 3099`；本地路径按需替换）；
- `curl`；生成哈希需要 Python 3 + `pip install argon2-cffi`（一次性）；
- TLS 证书一对 PEM（自签即可：`openssl req -x509 -newkey rsa:2048 -nodes
  -keyout key.pem -out cert.pem -days 365 -subj "/CN=localhost"`）。

## 逐步实操

### 1. 开发态两分钟：`--auth` 明文

```bash
rena serve --port 3099 --auth ops:'dev-only-pass'
curl -s http://127.0.0.1:3099/$/health          # → {"status":"ok"}（探活豁免）
curl -s -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'query=ASK { <urn:none> <urn:p> 1 }'
# → 401 + WWW-Authenticate: Basic realm="rena"
curl -s -u ops:dev-only-pass -G 'http://127.0.0.1:3099/dataset/default/query' \
  --data-urlencode 'query=ASK { <urn:none> <urn:p> 1 }'
# → {"boolean":false}（空库上问一个不存在的三元组）
```

要点：`--auth` 可重复传多组；启用后除三个探活端点（`/$/health`、`/$/ping`、
`/dataset/$/ping`）外全端点要求认证；明文形态租户恒为 default，**仅建议
开发/试用**——生产态换 `--auth-file`。

### 2. 生成 argon2id 哈希并写 auth.txt

`--auth-file` 支持四类行格式（`#` 注释与空行跳过；HASH 必须是 `$argon2id$` 开头的 PHC 串，推荐 `m=19456,t=2,p=1`，装载期拒绝 `m>131072` / `t>8` / `p>4`）：

- 两段：`USER:HASH`（`default` 租户）；
- 三段：`TENANT:USER:HASH`（显式租户）；
- 四段 / 五段（`v0.10.4` `DEC-016`）：`USER:HASH:PRINCIPAL:MAX_PROFILE` 或 `TENANT:USER:HASH:PRINCIPAL:MAX_PROFILE`，用于声明主体分类（`autonomous_agent` / `human_author` / `trusted_platform_proxy` / `system_admin`）与统一 `/mcp` 最高档案上限（`agent` / `author` / `admin`）。也可通过独立重复参数 `--auth-principal "[tenant:]user=principal[:max_profile]"` 绑定；**未显式声明主体分类的认证账号默认 fail-closed 视作 `autonomous_agent:agent`**。

多租户/代理委派时，仅认证为 `trusted_platform_proxy`（且有效档案允许时）的调用方可通过请求头 `X-Rena-On-Behalf-Of` 声明受托终端主体，并配合 `X-Rena-MCP-Profile: agent|author|admin` 请求当次调用档案——最终生效档案恒按 `min(credential_max_profile, requested)` 单调向下夹紧，绝不提权。

```bash
pip install argon2-cffi
python3 - <<'EOF'
from argon2 import PasswordHasher
# 参数与 rena 推荐缺省一致（m=19456 KiB, t=2, p=1——RFC 9106 低内存档）
ph = PasswordHasher(time_cost=2, memory_cost=19456, parallelism=1)
for pwd in ["ops-strong-pass", "alice-pass", "bob-pass"]:
    print(ph.hash(pwd))
EOF
# 每行输出形如：$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$<digest>
```

写入 `auth.txt`（盐随机——同口令每次输出不同，属正常）：

```text
# default 租户管理员
ops:$argon2id$v=19$m=19456,t=2,p=1$<盐1>$<摘要1>
# acme 租户两名成员（三段形态；租户名白名单 [A-Za-z0-9_-]）
acme:alice:$argon2id$v=19$m=19456,t=2,p=1$<盐2>$<摘要2>
acme:bob:$argon2id$v=19$m=19456,t=2,p=1$<盐3>$<摘要3>
```

安全行为（rena-server 实装）：校验按 PHC 自带参数做真实 argon2 运算；
未知用户走**等时哨兵**（与错密码同耗时形态，防用户枚举时序侧信道）；
`--auth` 与 `--auth-file` 可并用，同键以哈希面为准。

### 3. 写 acl.txt（per-dataset 三档授权）

每行 `[tenant:]user=datasets,r|rw|rwa`——`*` 可通配租户/用户/数据集段
（仅整段通配），多条规则**并集授权**，**未匹配任何规则 = 403（fail-closed）**：

```text
# 管理员：default 租户，全库读写+管理
ops=*,rwa
# acme:alice 对 project-a 读写（不含管理）
acme:alice=project-a,rw
# acme:bob 只读 public 库
acme:bob=public,r
# 任意租户的 reader 账号可读 demo
*:reader=demo,r
```

权限档与请求分类（rena-fuseki 请求分类器实测口径）：

| Op | 覆盖端点 |
|---|---|
| Read | `/v1/datasets`、`causal/v1` 读操作、统一 `/mcp` 读工具、`/dataset/{ds}/query`、`/sparql`、`/shacl`、`/data` GET、`/oag/tools*`、`/mcp`、`/version`、`/pins*`、agent 读面 |
| Write | `/v1/datasets` 与 `causal/v1` 写操作（不含 `proposals.decide`）、`/update`、`/data` PUT/POST/DELETE、`/action*`、`/oag/bulk-insert`、`/ontology/versions` POST、agent 写面 |
| Admin | `/v1/datasets` 建/删/compact/backup、**`causal/v1/branches` `proposals.decide`（提案 Approve/Reject/Commit）**、`/$/datasets`（建/列/删）、`/$/datasets/{ds}/backup`、`/migration`、服务级面（`/$/server`、`/$/metrics`、`/$/neurosym/models`、`/$/cluster/*`、`/ui*`） |

未知路径一律 403。注意：`--acl-file` 必须与 `--auth`/`--auth-file` 同启
（ACL 以认证身份为键；缺认证面 = 启动期报错 fail-fast，不会装出一个全 403
的服务）。

### 4. 组装完整启动命令（哈希 + ACL + TLS + 限流）

```bash
rena serve --port 3099 \
  --storage disk --dir /data/rena \
  --auth-file /etc/rena/auth.txt \
  --acl-file /etc/rena/acl.txt \
  --rate-limit 600 --rate-limit-burst 50 \
  --tls-cert /etc/rena/cert.pem --tls-key /etc/rena/key.pem \
  --max-datasets 20 \
  --auth-principal "default:ops=system_admin:admin" \
  --auth-principal "acme:alice=human_author:author" \
  --max-branches-per-dataset 64 --max-active-proposals-per-branch 256 --gc-interval-secs 60
```

- **因果分支配额与 GC（`v0.10.4`）**：默认每库最多 `64` 个活跃分支、每分支最多 `256` 个活跃提案、因果请求体上限 `--max-causal-payload-bytes`（默认 `2 MiB`，超限 `413`），配额超限返回 `429`，`--gc-interval-secs > 0` 启动后台确定性提案过期回收。

- **TLS**：证书+私钥成对给出即 HTTPS 直听（rustls ring provider，无 C 构建链）；
  只给一个启动即报错。TLS 已在反向代理终止的部署不传这组参数即可。
  自签证书调试时 `curl` 加 `-k` 跳过校验（步骤 5 的示例均走 HTTPS）。
- **限流**：`--rate-limit N` = 每 key 每分钟 N 次；`--rate-limit-burst B` =
  任意 1 秒内至多 B 次（缺省 B=N，须与 `--rate-limit` 同启）。超限
  **429 + `Retry-After`**。双层 key：认证请求按「租户:用户」计量，未认证
  请求按客户端 IP（401 前的爆破面同样被限）；三个探活端点豁免。
- 配额：`--max-datasets 20` 含静态注册库计数，动态建库触顶 429。

### 5. 多库生命周期：建、授权访问、删、配额

```bash
# 建库——dbType 只认 rena-mem | rena-disk（旧值 mem/tdb2 一律 400）
curl -s -u ops:ops-strong-pass -X POST \
  'https://localhost:3099/$/datasets?dbName=project-a&dbType=rena-disk'
# → 200 {"dbType":"rena-disk","name":"project-a"}

curl -s -u alice:alice-pass -X POST \
  'https://localhost:3099/dataset/project-a/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA { <urn:t:1> <urn:p> "v" }'
# → 204（alice 对 project-a 有 rw；租户来自 auth.txt 三段键，不在 HTTP 头里）

curl -s -u bob:bob-pass -X POST \
  'https://localhost:3099/dataset/project-a/update' \
  -H 'Content-Type: application/sparql-update' \
  --data-binary 'INSERT DATA { <urn:t:2> <urn:p> "v" }'
# → 403（bob 只有 public 读权限——ACL 未匹配即拒）

# 列库（Admin 档——alice/bob 均为 403）
curl -s -u ops:ops-strong-pass 'https://localhost:3099/$/datasets'

# 删库 = 注册摘除；disk 引擎数据目录保留，同名重建即恢复
curl -s -u ops:ops-strong-pass -X DELETE \
  'https://localhost:3099/$/datasets?dbName=project-a'
# → 200 {"deleted":"project-a"}
```

建库校验链：缺参 / 非法名（白名单 `^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$`）/
未知 dbType / dbType 与进程引擎不匹配（单进程单引擎）→ 400；已存在 → 409；
超 `--max-datasets` 配额 → 429。`/$/datasets` 有别名
`/dataset/$/datasets`（baseURL 含路径段的客户端兼容）。
动态库 unionDefaultGraph 缺省继承 `--union-default-graph-dynamic`，建库时
可用 `&unionDefaultGraph=true|false` 显式覆盖。

## 验证（精确断言式）

| 检查 | 断言 |
|---|---|
| 无凭证访问 query | 401，响应头含 `WWW-Authenticate: Basic realm="rena"` |
| 探活三端点无凭证 | 200 |
| ops 访问 `/$/datasets` | 200 |
| alice 访问 `/$/datasets` | 403（Admin 档） |
| alice 写 project-a | 204 |
| bob 写 project-a / 读 project-a | 403（acl 只有 public 读档） |
| `POST /$/datasets?dbName=bad/name&dbType=rena-disk` | 400（名非法） |
| `POST /$/datasets?dbName=x&dbType=tdb2` | 400（旧值拒收） |
| 建第 21 个库（`--max-datasets 20` 已满） | 429 |
| 1 分钟内第 601 次（`--rate-limit 600`）同 key 请求 | 429 + `Retry-After` 头 |
| `--acl-file` 不配 `--auth*` 启动 | 启动失败（fail-fast，不静默全 403） |
| 只给 `--tls-cert` 不给 `--tls-key` 启动 | 启动失败（参数解析期报错） |

## 边界与排障

- **租户在凭证文件里，不在 HTTP 头里**：Basic 头只有 user:pass；用户属于哪个
  租户由 `auth.txt` 的三段键决定。同名用户出现在多租户时，rena 按租户字典序
  依次验密（同名同密码则最小租户胜出）——避免跨租户建同名同密码账号。
- **`--auth` 明文面钉版恒 default 租户**（不扩三段语法）；混合装载时同键
  哈希优先。
- **ACL 是 fail-closed 铁律**：规则没写到的 = 拒，包括「用户认证成功但没有任何
  规则覆盖其租户/用户名」的形态。上线前用负向用例（步骤 5 的 bob 写 project-a）
  演练一遍。
- **`/$/datasets` 全方法 Admin 档**：动态建/列/删库都要管理权限；限流超限的
  429 会早于 ACL 判定（限流层在认证/授权之外先拦）。
- **删库不删数据**：DELETE 只摘注册（后续请求 404），disk 数据目录保留——
  同名重建即恢复全部数据；确要清除属文件系统运维动作。静态注册库（serve
  启动参数预建的）也可删，但重启即回。
- **限流是可用性护栏、fail-open**：内部锁异常时放行而非拒绝（保可用性）；
  它不是认证/授权的替代品。
- **集群 secret ≠ TLS**：`--cluster-secret` 是内部消息端点的共享密钥（明文
  形态），跨机房集群网段仍建议网络层隔离或叠加 TLS——见
  [deployment.md 场景六](../deployment.md#场景六集群高可用部署)。
- **认证豁免面固定三项**：`/$/health`、`/$/ping`、`/dataset/$/ping`——不要
  把业务端点寄望于豁免；CORS（always-on `Access-Control-Allow-Origin: *`）
  不影响认证要求。

## 深入

- 全部 CLI 参数（含联动校验语义）：[configuration.md](../configuration.md)；
- 端点速查与错误码表：[api-reference §0/§6/§7](../api-reference.md)；
- 契约 SSOT（auth/ACL/限流批次语义与偏差登记）：
  [HTTP API 与 MCP 参考 §0](../api-reference.md#0-认证)；
- 生产部署形态（compose/镜像/卷）：[deployment.md](../deployment.md)。
