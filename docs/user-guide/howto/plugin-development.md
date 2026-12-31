# 插件开发与统一网关接入快速上手（`rena-plugin/1`）

> 本文面向需要为统一二进制 `rena serve` 新增原生领域能力或 HTTP/MCP 扩展接口的开发者，遵循 [Rena 插件架构与注册协议标准（`rena-plugin/1`）](../../02-design/rena-plugin-standard.md) 与 [自研统一 API 与 MCP 网关标准（`rena-api/1`）](../../02-design/api/rena-api-standard.md)。
>
> **三层隔离模型（`Tenant -> Dataset -> Branch`）**：当扩展资源声明 `ResourceScope::Dataset` 或 `ResourceScope::Both` 时，统一使用 `/datasets/{dataset}/...` 隔离前缀与 `PluginRequest.dataset` 锚定到平台 `DatasetRegistry` 中的唯一数据库（`Both` 省略前缀时指向已注册 `default`；显式指定不存在 `{dataset}` 或 `default` 缺失一律 Fail-Closed 返回 `404`）。扩展插件严禁绕过 `DatasetRegistry` 在磁盘私建游离目录。

---

## 一、核心原则

1. **禁止另起独立二进制**：新增业务能力一律作为库 crate 接入 `crates/rena`，严禁创建 `crates/rena-*-server` 等独立 HTTP/MCP 进程。
2. **仅依赖纯轻量 SPI**：扩展插件通过 [crates/rena-plugin-spi](../../../crates/rena-plugin-spi/Cargo.toml) 声明清单、GVR 路由与结构化 MCP 工具，**单源双协议暴露**同一 `ApiExtensionPlugin::handle(PluginRequest)` 实现。
3. **网关零反向耦合**：`crates/rena-apiserver` 不直接依赖任何具体插件或能力引擎，只通过 `PluginRegistry` 动态发现与路由。

---

## 二、最小 `ApiExtensionPlugin` 实现示例

新建 crate（如 `crates/rena-plugin-inventory`），在 `Cargo.toml` 中仅声明 `rena-plugin-spi` 与 `serde_json`（如需领域引擎能力可叠加 `rena-world-api` / `rena-world-spi` / `rena-rdf`）：

```rust
use rena_plugin_spi::{
    ApiExtensionPlugin, ApiOp, HttpVerb, McpToolSpec, OperationSpec, PluginHealth, PluginKind,
    PluginManifest, PluginRequest, PluginResponse, PluginResult, RenaPlugin, ResourceScope,
    ResourceSpec, PLUGIN_CONTRACT_V1,
};
use serde_json::json;

pub struct DemoExtensionPlugin;

impl RenaPlugin for DemoExtensionPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.demo.items".into(),
            group: "demo".into(),
            version: "v1".into(),
            kind: PluginKind::Extension,
            summary: "Minimal GVR extension exposing demo/v1/items over HTTP & MCP".into(),
            capabilities: vec!["demo-items".into()],
            dependencies: Vec::new(),
        }
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::ready()
    }
}

impl ApiExtensionPlugin for DemoExtensionPlugin {
    fn resources(&self) -> Vec<ResourceSpec> {
        vec![ResourceSpec {
            name: "items".into(),
            singular: "item".into(),
            scope: ResourceScope::Both,
            summary: "Scoped or global demo items".into(),
            subresources: Vec::new(),
            operations: vec![OperationSpec {
                id: "demo.v1.items.get".into(),
                resource: "items".into(),
                http_method: HttpVerb::Get,
                path_template: "/items/{item}".into(),
                op: ApiOp::Read, // 由网关在调用插件前强制完成 Auth / Fail-Closed ACL
                summary: "Inspect a demo item".into(),
                mcp_tool: Some(McpToolSpec {
                    name: "demo_v1_items_get".into(),
                    description: "Inspect a demo item via unified /mcp".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": {
                            "dataset": { "type": "string" },
                            "item": { "type": "string" }
                        },
                        "required": ["item"]
                    }),
                }),
            }],
        }]
    }

    fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
        match req.operation_id.as_str() {
            "demo.v1.items.get" => Ok(PluginResponse::ok(json!({
                "dataset": req.dataset.unwrap_or_else(|| "default".into()),
                "item": req.path_params.get("item").cloned().unwrap_or_default(),
            }))),
            other => Err(rena_plugin_spi::PluginError::NotFound(other.into())),
        }
    }
}
```

---

## 三、注册进统一网关与启动开关

在 [crates/rena/src/apiserver_wiring.rs](../../../crates/rena/src/apiserver_wiring.rs) 的 `PluginRegistry` 装配流程中按 `--disable-plugin` 开关挂载扩展插件：

```rust
if !disabled.contains("rena.demo.items") {
    registry.register_extension(Arc::new(DemoExtensionPlugin))?;
}
```

完成后无需修改 `crates/rena-apiserver`，网关会自动生效以下能力（参考现有 [crates/rena-plugin-lo](../../../crates/rena-plugin-lo/Cargo.toml)）：

- 发现清单：`GET /v1/plugins`、`GET /v1/api`、`GET /v1/api/demo/v1`、`GET /v1/openapi.json`（OpenAPI 3.1.0）；
- 动态 HTTP：`GET /v1/api/demo/v1/items/{item}` 与 `GET /v1/api/demo/v1/datasets/{dataset}/items/{item}`；
- 统一 MCP：`POST /mcp` 的 `tools/list` 与 `tools/call`（v0.10.4 内置 **7 枚黄金原语** `world_dataset` + 6 枚世界原语 + 动态桥接 `--oag-tools-file` 的 `OagToolsPlugin`，受 `DEC-016` 三层权限裁剪约束；若插件显式将 `OperationSpec.mcp_tool` 设为 `None`，则仅暴露 HTTP GVR 路由而不直接膨胀 MCP 工具面，参见 `causal/v1/branches` 的 HTTP 与 MCP 解耦模式）；
- 运行时摘除：`rena serve --disable-plugin rena.demo.items`。

---

## 四、架构合规守卫验证

新增或修改插件后，务必运行内置架构检查（验证 `rena-plugin-spi` 纯度、`apiserver` 零反向依赖、单文件 `<= 600` 行及无新增独立二进制）：

```powershell
node scripts/harness/world-arch-check.mjs
node --test tests/harness/world-arch-check.test.mjs
```

如需进一步调试统一网关或 causal 分支实操，请返回 [Rena 统一服务端与 ON-HDS 引擎使用指南](../world-causal-engine.md)。
