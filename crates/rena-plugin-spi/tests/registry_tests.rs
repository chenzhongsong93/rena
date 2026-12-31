use rena_plugin_spi::{
    match_path_template, parse_path_template, ApiExtensionPlugin, ApiOp, CallerPrincipalKind,
    HttpVerb, McpProfile, McpToolBinding, McpToolSpec, OperationSpec, PathSegment, PluginCaller,
    PluginError, PluginHealth, PluginKind, PluginManifest, PluginRegistry, PluginRequest,
    PluginResponse, PluginResult, RenaPlugin, RequestTransport, ResourceScope, ResourceSpec,
    API_PROTOCOL_V1, PLUGIN_CONTRACT_V1,
};
use std::collections::BTreeMap;
use std::sync::Arc;

struct CapPlugin {
    id: &'static str,
    group: &'static str,
    caps: Vec<&'static str>,
    deps: Vec<&'static str>,
}

impl RenaPlugin for CapPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: self.id.into(),
            group: self.group.into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: format!("Test capability plugin {}", self.id),
            capabilities: self.caps.iter().map(|s| (*s).into()).collect(),
            dependencies: self.deps.iter().map(|s| (*s).into()).collect(),
        }
    }
}

struct MockSpacesPlugin {
    version: &'static str,
    plugin_id: &'static str,
    extra_op: bool,
    dup_tool_name: Option<&'static str>,
}

impl RenaPlugin for MockSpacesPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: self.plugin_id.into(),
            group: "causal".into(),
            version: self.version.into(),
            kind: PluginKind::Extension,
            summary: "Mock causal spaces extension".into(),
            capabilities: vec!["spaces".into()],
            dependencies: vec!["world-store".into()],
        }
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::ready().with_detail("spaces_active", serde_json::json!(1))
    }
}

impl ApiExtensionPlugin for MockSpacesPlugin {
    fn resources(&self) -> Vec<ResourceSpec> {
        let mut ops = vec![
            OperationSpec {
                id: format!("causal.{}.spaces.list", self.version),
                resource: "spaces".into(),
                http_method: HttpVerb::Get,
                path_template: "/spaces".into(),
                op: ApiOp::Read,
                summary: "List spaces".into(),
                mcp_tool: Some(McpToolSpec {
                    name: self
                        .dup_tool_name
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("causal_{}_spaces_list", self.version)),
                    description: "List registered spaces".into(),
                    input_schema: serde_json::json!({ "type": "object", "properties": {} }),
                }),
            },
            OperationSpec {
                id: format!("causal.{}.spaces.get", self.version),
                resource: "spaces".into(),
                http_method: HttpVerb::Get,
                path_template: "/spaces/{space}".into(),
                op: ApiOp::Read,
                summary: "Get space by id".into(),
                mcp_tool: None,
            },
            OperationSpec {
                id: format!("causal.{}.spaces.summary", self.version),
                resource: "spaces".into(),
                http_method: HttpVerb::Get,
                path_template: "/spaces/summary".into(),
                op: ApiOp::Read,
                summary: "Static summary route beats param route".into(),
                mcp_tool: None,
            },
            OperationSpec {
                id: format!("causal.{}.spaces.step", self.version),
                resource: "spaces".into(),
                http_method: HttpVerb::Post,
                path_template: "/spaces/{space}/branches/{branch}/step".into(),
                op: ApiOp::Write,
                summary: "Commit causal step".into(),
                mcp_tool: Some(McpToolSpec {
                    name: format!("causal_{}_spaces_step", self.version),
                    description: "Commit step".into(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": { "space": { "type": "string" } },
                        "required": ["space"]
                    }),
                }),
            },
        ];
        if self.extra_op {
            ops.push(OperationSpec {
                id: "causal.dup_route".into(),
                resource: "spaces".into(),
                http_method: HttpVerb::Get,
                path_template: "/spaces/{other}".into(),
                op: ApiOp::Read,
                summary: "Conflicting normalized param route".into(),
                mcp_tool: None,
            });
        }
        vec![ResourceSpec {
            name: "spaces".into(),
            singular: "space".into(),
            scope: ResourceScope::Both,
            summary: "Causal virtual worlds".into(),
            subresources: vec!["branches".into(), "step".into()],
            operations: ops,
        }]
    }

    fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
        Ok(PluginResponse::ok(serde_json::json!({
            "op": req.operation_id,
            "path_params": req.path_params,
            "transport": req.transport,
            "dataset": req.dataset,
        })))
    }
}

#[test]
fn manifest_validation_rejects_bad_contracts_and_identifiers() {
    let valid = PluginManifest {
        contract: PLUGIN_CONTRACT_V1.into(),
        id: "rena.store.rdf".into(),
        group: "storage".into(),
        version: "v1".into(),
        kind: PluginKind::Capability,
        summary: "RDF world store".into(),
        capabilities: vec!["world-store".into()],
        dependencies: vec![],
    };
    assert!(valid.validate().is_ok());

    let mut bad_contract = valid.clone();
    bad_contract.contract = "rena-plugin/99".into();
    assert!(matches!(
        bad_contract.validate(),
        Err(PluginError::InvalidManifest(_))
    ));

    let mut bad_id = valid.clone();
    bad_id.id = "Bad_ID!".into();
    assert!(matches!(
        bad_id.validate(),
        Err(PluginError::InvalidManifest(_))
    ));

    let mut bad_ver = valid.clone();
    bad_ver.version = "1.0".into();
    assert!(matches!(
        bad_ver.validate(),
        Err(PluginError::InvalidManifest(_))
    ));

    let mut bad_group = valid;
    bad_group.group = "bad/group".into();
    assert!(matches!(
        bad_group.validate(),
        Err(PluginError::InvalidManifest(_))
    ));
}

#[test]
fn registry_enforces_uniqueness_static_route_precedence_and_dual_dispatch() {
    let mut reg = PluginRegistry::new();
    reg.register_plugin(Arc::new(CapPlugin {
        id: "rena.store.mem",
        group: "storage",
        caps: vec!["world-store"],
        deps: vec![],
    }))
    .expect("registers cap plugin");

    // Duplicate ID must fail.
    let dup_cap = reg.register_plugin(Arc::new(CapPlugin {
        id: "rena.store.mem",
        group: "storage",
        caps: vec!["world-store"],
        deps: vec![],
    }));
    assert!(matches!(dup_cap, Err(PluginError::DuplicatePluginId(_))));

    reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v1alpha1",
        plugin_id: "rena.causal.spaces-alpha",
        extra_op: false,
        dup_tool_name: None,
    }))
    .expect("registers v1alpha1");
    reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v1",
        plugin_id: "rena.causal.spaces",
        extra_op: false,
        dup_tool_name: None,
    }))
    .expect("registers v1");

    reg.validate_dependencies().expect("dependencies satisfied");

    // Duplicate GVR fails.
    let dup_gv = reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v1",
        plugin_id: "rena.causal.spaces-other",
        extra_op: false,
        dup_tool_name: None,
    }));
    assert!(matches!(
        dup_gv,
        Err(PluginError::DuplicateApiGroupVersion { .. })
    ));

    // Conflicting MCP tool name across versions fails.
    let dup_mcp = reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v2",
        plugin_id: "rena.causal.spaces-v2",
        extra_op: false,
        dup_tool_name: Some("causal_v1_spaces_list"),
    }));
    assert!(matches!(dup_mcp, Err(PluginError::DuplicateMcpTool(_))));

    // Duplicate normalized param route inside one plugin fails.
    let dup_route = reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v2beta1",
        plugin_id: "rena.causal.spaces-v2beta1",
        extra_op: true,
        dup_tool_name: None,
    }));
    assert!(matches!(dup_route, Err(PluginError::DuplicateRoute(_))));

    // Discovery checks preferred_version selects v1 over v1alpha1.
    let groups = reg.list_api_groups();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].group, "causal");
    assert_eq!(groups[0].preferred_version, "v1");

    let disc = reg.discover_api_version("causal", "v1").unwrap();
    assert_eq!(disc.protocol, API_PROTOCOL_V1);
    assert_eq!(disc.resources.len(), 1);

    // Static `/spaces/summary` beats param `/spaces/{space}`.
    let summary_route = reg
        .resolve_http("causal", "v1", HttpVerb::Get, "/spaces/summary", false)
        .expect("matches static summary");
    assert_eq!(summary_route.operation.id, "causal.v1.spaces.summary");

    let param_route = reg
        .resolve_http("causal", "v1", HttpVerb::Get, "/spaces/guandu", true)
        .expect("matches space param");
    assert_eq!(param_route.operation.id, "causal.v1.spaces.get");
    assert_eq!(
        param_route.path_params.get("space").map(String::as_str),
        Some("guandu")
    );
    assert_eq!(
        reg.classify_http_op(
            "causal",
            "v1",
            HttpVerb::Post,
            "/spaces/guandu/branches/main/step",
            false
        ),
        Some(ApiOp::Write)
    );
    assert_eq!(
        reg.classify_http_op("causal", "v1", HttpVerb::Delete, "/spaces/guandu", false),
        None
    );

    // MCP dispatch shares the exact same plugin handler.
    let mcp_route = reg
        .resolve_mcp_tool("causal_v1_spaces_step")
        .expect("finds mcp tool");
    assert_eq!(mcp_route.scope, ResourceScope::Both);
    assert!(mcp_route.scope.binds_dataset());
    let resp = mcp_route
        .plugin
        .handle(PluginRequest {
            operation_id: mcp_route.operation.id,
            group: mcp_route.group,
            version: mcp_route.version,
            resource: mcp_route.operation.resource,
            dataset: Some("tenant-a".into()),
            http_method: HttpVerb::Post,
            path: "/spaces/guandu/branches/main/step".into(),
            path_params: BTreeMap::from([
                ("space".into(), "guandu".into()),
                ("branch".into(), "main".into()),
            ]),
            query_params: BTreeMap::new(),
            body: serde_json::json!({}),
            caller: PluginCaller {
                tenant: Some("default".into()),
                user: Some("alice".into()),
                authenticated: true,
                ..Default::default()
            },
            transport: RequestTransport::Mcp,
            request_id: Some("req-1".into()),
            headers: BTreeMap::new(),
        })
        .expect("handles request");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body["dataset"], "tenant-a");

    // Traversal rejected by match_path_template.
    assert!(match_path_template("/spaces/{space}", "/spaces/..").is_none());
    assert!(match_path_template("/spaces/{space}", "/spaces//sub").is_none());
}

#[test]
fn registry_rejects_missing_capability_dependency_and_scoped_mismatch() {
    struct GlobalOnlyPlugin;
    impl RenaPlugin for GlobalOnlyPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                contract: PLUGIN_CONTRACT_V1.into(),
                id: "rena.ext.global-only".into(),
                group: "ops".into(),
                version: "v1".into(),
                kind: PluginKind::Extension,
                summary: "Global only".into(),
                capabilities: vec![],
                dependencies: vec!["missing-cap".into()],
            }
        }
    }
    impl ApiExtensionPlugin for GlobalOnlyPlugin {
        fn resources(&self) -> Vec<ResourceSpec> {
            vec![ResourceSpec {
                name: "status".into(),
                singular: "status".into(),
                scope: ResourceScope::Global,
                summary: "Global status".into(),
                subresources: vec![],
                operations: vec![OperationSpec {
                    id: "ops.v1.status.get".into(),
                    resource: "status".into(),
                    http_method: HttpVerb::Get,
                    path_template: "/status".into(),
                    op: ApiOp::Read,
                    summary: "Read global status".into(),
                    mcp_tool: None,
                }],
            }]
        }
        fn handle(&self, _req: PluginRequest) -> PluginResult<PluginResponse> {
            Ok(PluginResponse::error(404, "not_found", "none", None))
        }
    }

    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(GlobalOnlyPlugin)).unwrap();
    assert!(reg
        .resolve_http("ops", "v1", HttpVerb::Get, "/status", false)
        .is_some());
    assert!(reg
        .resolve_http("ops", "v1", HttpVerb::Get, "/status", true)
        .is_none());
    assert!(matches!(
        reg.validate_dependencies(),
        Err(PluginError::MissingDependency { .. })
    ));
}

#[test]
fn registry_supports_decoupled_mcp_bindings_profiles_and_human_exemption() {
    struct DecoupledPlugin;
    impl RenaPlugin for DecoupledPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                contract: PLUGIN_CONTRACT_V1.into(),
                id: "rena.ext.decoupled".into(),
                group: "causal".into(),
                version: "v1".into(),
                kind: PluginKind::Extension,
                summary: "Decoupled MCP tools".into(),
                capabilities: vec![],
                dependencies: vec![],
            }
        }
    }
    impl ApiExtensionPlugin for DecoupledPlugin {
        fn resources(&self) -> Vec<ResourceSpec> {
            vec![ResourceSpec {
                name: "branches".into(),
                singular: "branch".into(),
                scope: ResourceScope::Both,
                summary: "Branches HTTP".into(),
                subresources: vec![],
                operations: vec![OperationSpec {
                    id: "causal.v1.branches.list".into(),
                    resource: "branches".into(),
                    http_method: HttpVerb::Get,
                    path_template: "/branches".into(),
                    op: ApiOp::Read,
                    summary: "HTTP only op".into(),
                    mcp_tool: Some(McpToolSpec {
                        name: "legacy_should_not_expose".into(),
                        description: "Skipped when mcp_tools() returns bindings".into(),
                        input_schema: serde_json::json!({ "type": "object" }),
                    }),
                }],
            }]
        }

        fn mcp_tools(&self) -> Vec<McpToolBinding> {
            vec![McpToolBinding {
                operation_id: "causal.v1.mcp.timeline".into(),
                resource: "branches".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Write,
                action_ops: BTreeMap::from([("list".into(), ApiOp::Read)]),
                min_profile: McpProfile::Agent,
                action_min_profiles: BTreeMap::from([("delete".into(), McpProfile::Author)]),
                default_action: Some("list".into()),
                spec: McpToolSpec {
                    name: "world_timeline".into(),
                    description: "Full timeline tool".into(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": { "action": { "enum": ["list", "delete"] } }
                    }),
                },
                agent_spec: Some(McpToolSpec {
                    name: "world_timeline".into(),
                    description: "Agent timeline tool".into(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": { "action": { "enum": ["list"] } }
                    }),
                }),
            }]
        }

        fn handle(&self, _req: PluginRequest) -> PluginResult<PluginResponse> {
            Ok(PluginResponse::ok(serde_json::json!({ "ok": true })))
        }
    }

    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(DecoupledPlugin)).unwrap();
    let tools = reg.list_mcp_tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec.name, "world_timeline");
    assert!(reg.resolve_mcp_tool("legacy_should_not_expose").is_none());

    let route = reg.resolve_mcp_tool("world_timeline").expect("decoupled");
    assert!(route.decoupled);
    assert_eq!(route.binding.effective_acl_op(Some("list")), ApiOp::Read);
    assert_eq!(route.binding.effective_acl_op(Some("delete")), ApiOp::Write);
    assert_eq!(
        route.binding.required_profile_for_action(Some("list")),
        McpProfile::Agent
    );
    assert_eq!(
        route.binding.required_profile_for_action(Some("delete")),
        McpProfile::Author
    );
    assert_eq!(
        route
            .binding
            .spec_for_profile(McpProfile::Agent)
            .description,
        "Agent timeline tool"
    );
    assert_eq!(
        route
            .binding
            .spec_for_profile(McpProfile::Author)
            .description,
        "Full timeline tool"
    );

    let unauth_human = PluginCaller {
        authenticated: false,
        principal_kind: CallerPrincipalKind::HumanAuthor,
        ..Default::default()
    };
    assert!(!unauth_human.is_human_exempt());

    let proxy_no_obo = PluginCaller {
        authenticated: true,
        principal_kind: CallerPrincipalKind::TrustedPlatformProxy,
        on_behalf_of: None,
        ..Default::default()
    };
    assert!(!proxy_no_obo.is_human_exempt());

    let proxy_with_obo = PluginCaller {
        authenticated: true,
        principal_kind: CallerPrincipalKind::TrustedPlatformProxy,
        on_behalf_of: Some("alice".into()),
        ..Default::default()
    };
    assert!(proxy_with_obo.is_human_exempt());
}

#[test]
fn register_extension_allows_mcp_only_plugin_and_rejects_empty_surface() {
    struct McpOnlyPlugin {
        include_mcp: bool,
    }
    impl RenaPlugin for McpOnlyPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                contract: PLUGIN_CONTRACT_V1.into(),
                id: if self.include_mcp {
                    "test.mcp.only".into()
                } else {
                    "test.empty.ext".into()
                },
                group: if self.include_mcp {
                    "oag".into()
                } else {
                    "emptyext".into()
                },
                version: "v1".into(),
                kind: PluginKind::Extension,
                summary: "MCP-only extension plugin".into(),
                capabilities: vec![],
                dependencies: vec![],
            }
        }
    }
    impl ApiExtensionPlugin for McpOnlyPlugin {
        fn resources(&self) -> Vec<ResourceSpec> {
            Vec::new()
        }

        fn mcp_tools(&self) -> Vec<McpToolBinding> {
            if !self.include_mcp {
                return Vec::new();
            }
            vec![McpToolBinding {
                operation_id: "oag.v1.tool.ping".into(),
                resource: "tools".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Read,
                action_ops: BTreeMap::new(),
                min_profile: McpProfile::Agent,
                action_min_profiles: BTreeMap::new(),
                default_action: None,
                spec: McpToolSpec {
                    name: "ping_oag".into(),
                    description: "Ping OAG tool".into(),
                    input_schema: serde_json::json!({ "type": "object" }),
                },
                agent_spec: None,
            }]
        }

        fn handle(&self, _req: PluginRequest) -> PluginResult<PluginResponse> {
            Ok(PluginResponse::ok(serde_json::json!({ "pong": true })))
        }
    }

    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(McpOnlyPlugin { include_mcp: true }))
        .expect("MCP-only extension plugin should register");
    assert!(reg.resolve_mcp_tool("ping_oag").is_some());

    let err = reg
        .register_extension(Arc::new(McpOnlyPlugin { include_mcp: false }))
        .expect_err("extension with neither ResourceSpec nor McpToolBinding must fail");
    assert!(
        err.to_string().contains("ResourceSpec or McpToolBinding"),
        "unexpected error: {err}"
    );
}

#[test]
fn param_action_precedence_percent_decode_and_duplicate_checks() {
    struct ActionRouterPlugin;
    impl RenaPlugin for ActionRouterPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                contract: PLUGIN_CONTRACT_V1.into(),
                id: "rena.ext.lo.test".into(),
                group: "lo".into(),
                version: "v1".into(),
                kind: PluginKind::Extension,
                summary: "Action route precedence test".into(),
                capabilities: vec![],
                dependencies: vec![],
            }
        }
    }
    impl ApiExtensionPlugin for ActionRouterPlugin {
        fn resources(&self) -> Vec<ResourceSpec> {
            vec![ResourceSpec {
                name: "refs".into(),
                singular: "ref".into(),
                scope: ResourceScope::Both,
                summary: "Refs".into(),
                subresources: vec![],
                operations: vec![
                    OperationSpec {
                        id: "lo.v1.refs.get".into(),
                        resource: "refs".into(),
                        http_method: HttpVerb::Post,
                        path_template: "/refs/{ref}".into(),
                        op: ApiOp::Read,
                        summary: "Catch-all param POST".into(),
                        mcp_tool: None,
                    },
                    OperationSpec {
                        id: "lo.v1.refs.fork".into(),
                        resource: "refs".into(),
                        http_method: HttpVerb::Post,
                        path_template: "/refs/{ref}:fork".into(),
                        op: ApiOp::Write,
                        summary: "Fork ref".into(),
                        mcp_tool: None,
                    },
                    OperationSpec {
                        id: "lo.v1.refs.reconcile".into(),
                        resource: "refs".into(),
                        http_method: HttpVerb::Post,
                        path_template: "/refs/canonical:reconcile".into(),
                        op: ApiOp::Write,
                        summary: "Static reconcile".into(),
                        mcp_tool: None,
                    },
                ],
            }]
        }
        fn handle(&self, _req: PluginRequest) -> PluginResult<PluginResponse> {
            Ok(PluginResponse::ok(serde_json::json!({})))
        }
    }

    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(ActionRouterPlugin))
        .expect("registers static > param:action > param");

    // Static segment `/refs/canonical:reconcile` beats `/refs/{ref}:fork` and `/refs/{ref}`.
    let r_rec = reg
        .resolve_http(
            "lo",
            "v1",
            HttpVerb::Post,
            "/refs/canonical:reconcile",
            true,
        )
        .expect("reconcile resolves");
    assert_eq!(r_rec.operation.id, "lo.v1.refs.reconcile");
    assert!(r_rec.path_params.is_empty());

    // ParamAction beats Param; supports percent-decoded colon without treating `+` as space.
    let r_fork = reg
        .resolve_http("lo", "v1", HttpVerb::Post, "/refs/branch%3Awt+1:fork", true)
        .expect("fork resolves");
    assert_eq!(r_fork.operation.id, "lo.v1.refs.fork");
    assert_eq!(
        r_fork.path_params.get("ref").map(String::as_str),
        Some("branch:wt+1")
    );

    // Literal colon in ref name still works via rsplit_once(':').
    let r_fork_lit = reg
        .resolve_http("lo", "v1", HttpVerb::Post, "/refs/branch:wt-1:fork", true)
        .expect("literal colon fork resolves");
    assert_eq!(r_fork_lit.operation.id, "lo.v1.refs.fork");
    assert_eq!(
        r_fork_lit.path_params.get("ref").map(String::as_str),
        Some("branch:wt-1")
    );

    // Non-matching action falls back to `/refs/{ref}`.
    let r_param = reg
        .resolve_http("lo", "v1", HttpVerb::Post, "/refs/branch%3Awt-1", true)
        .expect("param resolves");
    assert_eq!(r_param.operation.id, "lo.v1.refs.get");
    assert_eq!(
        r_param.path_params.get("ref").map(String::as_str),
        Some("branch:wt-1")
    );

    // Malformed brace syntax rejected; duplicate `{*}:fork` detected by registry.
    assert!(parse_path_template("/refs/{ref}:").is_err());
    assert!(parse_path_template("/refs/{bad name}:fork").is_err());
    assert_eq!(
        parse_path_template("/refs/canonical:reconcile").unwrap(),
        vec![
            PathSegment::Static("refs".into()),
            PathSegment::Static("canonical:reconcile".into()),
        ]
    );
    assert_eq!(
        parse_path_template("/refs/{ref}:fork").unwrap(),
        vec![
            PathSegment::Static("refs".into()),
            PathSegment::ParamAction {
                param: "ref".into(),
                action: "fork".into(),
            },
        ]
    );

    let err_structured = PluginError::Structured {
        status: 428,
        code: "PRECONDITION_REQUIRED".into(),
        message: "If-Match required".into(),
        details: serde_json::json!({ "expected": "epoch:1" }),
    };
    assert!(err_structured.to_string().contains("428"));
}

#[test]
fn preferred_version_selects_highest_sorted_version_and_none_for_unknown_group() {
    let mut reg = PluginRegistry::new();
    assert_eq!(reg.preferred_version("causal"), None);

    reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v1alpha1",
        plugin_id: "rena.causal.alpha",
        extra_op: false,
        dup_tool_name: None,
    }))
    .unwrap();
    assert_eq!(reg.preferred_version("causal").as_deref(), Some("v1alpha1"));

    reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v1",
        plugin_id: "rena.causal.v1",
        extra_op: false,
        dup_tool_name: None,
    }))
    .unwrap();
    assert_eq!(reg.preferred_version("causal").as_deref(), Some("v1"));

    reg.register_extension(Arc::new(MockSpacesPlugin {
        version: "v2",
        plugin_id: "rena.causal.v2",
        extra_op: false,
        dup_tool_name: None,
    }))
    .unwrap();
    assert_eq!(reg.preferred_version("causal").as_deref(), Some("v2"));
    assert_eq!(reg.preferred_version("unknown"), None);
}
