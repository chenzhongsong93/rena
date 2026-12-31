//! HTTP 认证策略（批 AB ADR-AB1）：AuthPolicy trait + axum middleware。
//!
//! 豁免面（对齐 Fuseki shiro 缺省口径）：`/$/health`、`/$/ping`、
//! `/dataset/$/ping` 探活开放；其余全保护（含 query/update/data/shacl/
//! admin/ui）。实现侧（BasicAuthUsers）在 rena-server（策略消费方实现
//! trait——依赖方向 rena-server → rena-fuseki，红线 10 不涉）。
//! None = 禁用（缺省，既有部署零破坏）。
//!
//! 批 AI（ADR-AI2）：per-dataset ACL 面——`Op` 三档（Read/Write/Admin）、
//! `AclPolicy` trait（user × dataset × op → bool，未匹配 = 拒 = fail-closed）
//! 以及 `acl_middleware`（auth 之后、路由之前裁剪）。ACL 需要已认证用户名：
//! auth_middleware 经 `authenticate` 解出用户名后以 `VerifiedUser` 扩展注入
//! 请求；acl 层读不到该扩展（auth 缺席或第三方策略未提供用户名）一律 403
//! ——防御性 fail-closed（CLI 装配面另有 --acl-file 须配 --auth/--auth-file
//! 的 fail-fast 预拦截）。
//!
//! 批 AL（ADR-AL2）：租户进授权键——`VerifiedUser` 扩为 {tenant, user}
//! 两字段，`authenticate` 返回 `VerifiedUser`，`AclPolicy::authorize` 升
//! 四参 (tenant, user, dataset, op)。无租户段规则/明文 --auth 恒落
//! `DEFAULT_TENANT`（"default"）——批 AI 行为在 default 租户下逐字不变
//! （零退化硬前提）。

use axum::extract::State;
use axum::http::{header, HeaderMap, Method, Request, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::collections::BTreeSet;
use std::sync::Arc;

/// 缺省租户名（批 AL ADR-AL2 SSOT）：`--auth-file`/`--acl-file` 缺省段的
/// 租户、明文 `--auth` 形态的恒定租户。rena-server 装载器与 ACL 解析共用
pub const DEFAULT_TENANT: &str = "default";

/// 认证策略：校验请求头（Ok = 放行；Err = 拒绝理由，统一 401 不泄漏细节）。
/// 批 AI（ADR-AI2）：新增 `authenticate`（成功时返回用户名）——ACL 消费面；
/// 缺省实现委托 verify 返回空用户名（第三方仅实现 verify 的旧形态零破坏，
/// Gateway 主体类别（供 Unified API Gateway 与 Living Ontology 治理识别豁免与代持权限；默认 fail-closed `AutonomousAgent`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum AuthPrincipalKind {
    #[default]
    AutonomousAgent,
    HumanAuthor,
    TrustedPlatformProxy,
    SystemAdmin,
}

impl AuthPrincipalKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "autonomous_agent" | "agent" => Some(Self::AutonomousAgent),
            "human_author" | "author" | "human" => Some(Self::HumanAuthor),
            "trusted_platform_proxy" | "trusted_proxy" | "proxy" => {
                Some(Self::TrustedPlatformProxy)
            }
            "system_admin" | "admin" => Some(Self::SystemAdmin),
            _ => None,
        }
    }

    pub fn default_max_mcp_profile(self) -> AuthMcpProfile {
        match self {
            Self::AutonomousAgent => AuthMcpProfile::Agent,
            Self::HumanAuthor | Self::TrustedPlatformProxy => AuthMcpProfile::Author,
            Self::SystemAdmin => AuthMcpProfile::Admin,
        }
    }
}

/// 凭证允许暴露的 `/mcp` 最高能力挡位（`Agent < Author < Admin`；默认 fail-closed `Agent`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum AuthMcpProfile {
    #[default]
    Agent,
    Author,
    Admin,
}

impl AuthMcpProfile {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agent" => Some(Self::Agent),
            "author" => Some(Self::Author),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// 但空用户名在 ACL 层 fail-closed 403）。
/// 批 AL（ADR-AL2）：返回值升 `VerifiedUser`（tenant + user 双字段——租户
/// 进授权键；缺省实现两字段皆空 = ACL 面照旧 fail-closed）
pub trait AuthPolicy: Send + Sync {
    fn verify(&self, headers: &HeaderMap) -> Result<(), String>;

    /// 校验并解出 (tenant, user)（user 空 = 策略不提供用户名——ACL 面将拒绝）
    fn authenticate(&self, headers: &HeaderMap) -> Result<VerifiedUser, String> {
        self.verify(headers).map(|_| VerifiedUser::empty())
    }

    /// 解析主体分类与 `/mcp` 最高档案上限（缺省实现 fail-closed 返回 `(AutonomousAgent, Agent)`）。
    fn caller_profile(&self, _tenant: &str, _user: &str) -> (AuthPrincipalKind, AuthMcpProfile) {
        (AuthPrincipalKind::AutonomousAgent, AuthMcpProfile::Agent)
    }

    /// 解析认证主体的 Mandatory RLS `(allow_markings, deny_markings)`；缺省皆空（Fail-Closed）。
    fn caller_markings(&self, _tenant: &str, _user: &str) -> (BTreeSet<String>, BTreeSet<String>) {
        (BTreeSet::new(), BTreeSet::new())
    }
}

/// dataset 面 ACL 操作三档（偏序 Read < Write < Admin，ADR-AI2）
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Op {
    /// 只读（query/sparql GET·POST、GSP GET、/shacl 校验读）
    Read,
    /// 写（/update、GSP PUT/POST/DELETE）
    Write,
    /// 管理（/$/datasets 建/列/删 + 非数据集面 /$/server、/$/metrics、/ui）
    Admin,
}

/// dataset 级授权策略：tenant × user × dataset × op → bool（false = 拒 =
/// fail-closed；实现侧规则表见 rena-server DatasetAcl，ADR-AI2 批 AL 升
/// 租户维度）
pub trait AclPolicy: Send + Sync {
    /// 批 AL（ADR-AL2）：tenant 进授权键——(tenant, user, dataset, op)
    /// 四元组匹配；无租户语义的旧实现在 default 租户外的请求恒拒
    fn authorize(&self, tenant: &str, user: &str, dataset: &str, op: Op) -> bool;

    /// 批 CE（P3 #11 回拉②）：action 级授权——action submit 路径（
    /// `/action/{local}` POST / `/action?actionType=` POST）提取的 ActionType
    /// 本地名进判定键。缺省实现委托 `authorize`（第三方仅实现 op 档的旧形态
    /// **零退化**）；rena-server DatasetAcl 覆写为「存在 action 级规则则须
    /// 命中含写档，否则回退 op 档」
    fn authorize_action(
        &self,
        tenant: &str,
        user: &str,
        dataset: &str,
        _action_local: &str,
        op: Op,
    ) -> bool {
        self.authorize(tenant, user, dataset, op)
    }
}

/// 已认证身份（auth_middleware 注入请求扩展；ACL/限流层消费——非 Clone
/// 策略不可仿冒：仅 auth 层写入）。批 AL（ADR-AL2）：扩 tenant 字段
/// （来源 = --auth-file 三段行 `tenant:user:hash` 的租户段；缺省段/明文
/// --auth 形态恒 `DEFAULT_TENANT`）
#[derive(Clone, Debug)]
pub struct VerifiedUser {
    /// 租户名（白名单 [A-Za-z0-9_-]，装载器校验；空 = 策略不提供身份）
    pub tenant: String,
    /// 用户名（空 = 策略不提供身份——ACL 面 fail-closed）
    pub user: String,
}

impl VerifiedUser {
    /// 空身份（AuthPolicy::authenticate 缺省实现——仅实现 verify 的第三方
    /// 策略零破坏；空 user 不注入扩展 → ACL 403 / 限流走 IP 键）
    pub fn empty() -> Self {
        Self {
            tenant: String::new(),
            user: String::new(),
        }
    }
}

/// 豁免路径（探活开放——认证/ACL/限流面故障时健康检查仍可达；批 AB 与批
/// AI/AL 同一面，ACL/限流层不收紧豁免）
pub(crate) fn is_exempt(path: &str) -> bool {
    matches!(path, "/$/health" | "/$/ping" | "/dataset/$/ping")
}

/// auth middleware（批 AB：from_fn_with_state，装配为最外层——401 快速失败）
/// 批 AI（ADR-AI2）：改走 authenticate——成功且用户名非空时注入
/// `VerifiedUser` 扩展（ACL 层零二次解析/零二次哈希）
/// 批 AL（ADR-AL2）：VerifiedUser 携带 {tenant, user} 双字段
pub async fn auth_middleware(
    State(policy): State<Arc<dyn AuthPolicy>>,
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if is_exempt(req.uri().path()) {
        return next.run(req).await;
    }
    match policy.authenticate(req.headers()) {
        Ok(vu) => {
            if !vu.user.is_empty() {
                req.extensions_mut().insert(vu);
            }
            next.run(req).await
        }
        Err(reason) => {
            // 批 BI（日志规范 S1，RENA-ARCH-002）：401 认证拒绝 WARN——服务端
            // 留档（撞库/爆破第一观测点）。批 AB「最小信息面」裁决约束的是
            // 响应面（不向请求方泄露内部结构），服务端日志不外泄，不违背；
            // 本层在 trace 层之外（span 继承不可用）——method/path/ip 显式
            // 携带（规范 §3.3）。ip 取 ConnectInfo（缺席 = None，限流层同源）
            tracing::warn!(
                method = %req.method(),
                path = %crate::observability::sanitize_log_text(req.uri().path(), 128),
                ip = ?crate::observability::remote_ip(&req),
                reason = %crate::observability::sanitize_log_text(&reason, 64),
                "auth 拒绝（401）"
            );
            // 批 BI（日志规范 §7）：边界拒绝纳入 requests_total（原双盲）
            crate::observability::record_boundary_rejection(req.uri().path());
            // RFC 7617：401 须带 WWW-Authenticate 挑战头；拒绝理由不进响应体
            //（最小信息面——防用户枚举/策略探测）
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, r#"Basic realm="rena""#)],
                "unauthorized",
            )
                .into_response()
        }
    }
}

/// ACL middleware（批 AI ADR-AI2）：auth 之后、路由之前——经 `VerifiedUser`
/// 扩展取用户名（缺席 = 403 fail-closed），按 (path, method) 分类出
/// (dataset, op) 查询 AclPolicy；未匹配/未知路径一律 403（fail-closed，
/// 不泄漏路由表信息）。豁免面与 auth 同一清单（探活不属 ACL 管辖）。
/// 批 AL（ADR-AL2）：授权键升 (tenant, user, dataset, op) 四元组
pub async fn acl_middleware(
    State(acl): State<Arc<dyn AclPolicy>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if is_exempt(req.uri().path()) {
        return next.run(req).await;
    }
    let Some(vu) = req.extensions().get::<VerifiedUser>() else {
        // auth 未前置（装配错误）或策略不提供用户名——拒（不 401：认证
        // 层职责在前，此处是授权失败 403）
        // 批 BI（日志规范 S2）：ACL 拒绝 WARN——无身份态 reason=no_identity
        tracing::warn!(
            method = %req.method(),
            path = %crate::observability::sanitize_log_text(req.uri().path(), 128),
            reason = "no_identity",
            "ACL 拒绝（403）"
        );
        crate::observability::record_boundary_rejection(req.uri().path());
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    };
    // CH: authenticated static UI grants no data access; context filters by this ACL.
    if crate::ui_security::is_console_resource(req.uri().path(), req.method()) {
        return next.run(req).await;
    }
    match classify(req.uri(), req.method()) {
        Some((ds, op)) => {
            // 批 CE（P3 #11 回拉②）：action submit 路径提取 ActionType 本地名
            // 走 action 级判定（无 action 级规则时 DatasetAcl 回退 op 档——
            // 零退化）；其余路径维持 op 档
            let granted = match classify_action_local(req.uri(), req.method()) {
                Some(local) => acl.authorize_action(&vu.tenant, &vu.user, &ds, &local, op),
                None => acl.authorize(&vu.tenant, &vu.user, &ds, op),
            };
            if granted {
                next.run(req).await
            } else {
                acl_deny(&req, vu, Some((&ds, op)))
            }
        }
        None => acl_deny(&req, vu, None),
    }
}

/// ACL 403 拒绝出口（批 BI 日志规范 S2 WARN + requests_total 记账——原
/// acl_middleware 尾段提取，批 CE 分类臂扩展后双调用点收口单源）
fn acl_deny(
    req: &Request<axum::body::Body>,
    vu: &VerifiedUser,
    hit: Option<(&str, Op)>,
) -> Response {
    // 批 BI（日志规范 S2）：ACL 拒绝 WARN——已过认证故 user/tenant 有值；
    // 未分类路径（fail-closed 面）reason=unclassified；不落规则表本体
    //（规范 §4.4 永不落盘清单）。本层在 trace 层之外，字段显式携带
    let (ds, op, reason) = match hit {
        Some((ds, op)) => (
            crate::observability::sanitize_log_text(ds, 128),
            format!("{op:?}"),
            "no_match",
        ),
        None => ("-".to_string(), "-".to_string(), "unclassified"),
    };
    tracing::warn!(
        user = %crate::observability::sanitize_log_text(&vu.user, 128),
        tenant = %vu.tenant,
        ds = %ds,
        op = %op,
        reason,
        "ACL 拒绝（403）"
    );
    crate::observability::record_boundary_rejection(req.uri().path());
    (StatusCode::FORBIDDEN, "forbidden").into_response()
}

/// 请求 → (dataset, op) 分类（ADR-AI2 口径）：
/// - `/dataset/{ds}/query|sparql` → Read；`/update` → Write；
///   `/data` GET → Read、PUT/POST/DELETE → Write；`/shacl` → Read（校验不改库）
/// - 批 AO（ADR-AO1/AO3）：`/action` GET → Read（列表元数据面）、POST → Write
///   （提交管线写库）；`/action/{local}` POST → Write；`/oag/bulk-insert` → Write
///   （任务书「Write 档」口径按 GSP 先例细化：写动词 Write、GET 元数据 Read）
/// - 批 AP（ADR-AP2）：`/oag/tools` GET/POST → Read（agent 发现/调用面——
///   DataTool = 查询；ActionTool 写委托经 Read 面可达 = v2 已知边界，
///   写侧收紧归 v3 工具级 ACL，台账落档）
/// - `/$/datasets` 与别名 `/dataset/$/datasets`（全部方法）→ Admin，dataset =
///   query 参 dbName（缺席 = "*"——列表/通配语义）
/// - 非数据集面 `/$/server`、`/$/ready`、`/$/metrics`、`/$/neurosym/models`、`/$/cluster/
///   status`、`/$/cluster/members`、`/ui*` → ("*", Admin)（服务级信息面归
///   Admin 档，ADR-AI2 注记；批 AR ADR-AR2 加列 neurosym 管理端点——模型
///   注册表元数据同服务级面；批 BU T4 加列集群观测/成员变更端点——集群
///   拓扑属服务级操作面，members 为变更动词从严 Admin）
/// - 批 BZ（ADR-BZ2/BZ3）：`/version` 与 `/pins*`（三动词）恒 Read（钉扎
///   注册表 = 读面管理）；`/ontology/versions` GET → Read、POST → Write
///   （注册写库）；会话 resume 经 `agent/sessions/` 前缀归 Read（ADR-BZ5）
/// - 其余（未知路径/{ds} 未知子面）→ None = fail-closed 拒
fn classify(uri: &Uri, method: &Method) -> Option<(String, Op)> {
    let path = uri.path();
    // admin 面（含别名——$ 字面段，非 {ds} 通配）
    if path == "/$/datasets" || path == "/dataset/$/datasets" {
        let ds = query_param(uri.query(), "dbName").unwrap_or_else(|| "*".to_string());
        return Some((ds, Op::Admin));
    }
    // 批 BV（ADR-BV5）：/$/datasets/{ds}/backup——在线备份（运维动作）→
    // dataset 键 Admin 档（与 /$/datasets 建删库同一从严档）
    // Issue #95：/$/datasets/{ds}/rulesets*——持久化 SRL 规则集 CRUD（Read/Write）
    // 与只读快照评估 evaluate（Read）
    if let Some(rest) = path.strip_prefix("/$/datasets/") {
        if let Some((ds, tail)) = rest.split_once('/') {
            if ds.is_empty() {
                return None;
            }
            if tail == "backup" {
                return Some((ds.to_string(), Op::Admin));
            }
            if tail == "rulesets" {
                return match *method {
                    Method::GET => Some((ds.to_string(), Op::Read)),
                    Method::POST => Some((ds.to_string(), Op::Write)),
                    _ => None,
                };
            }
            if let Some(id_part) = tail.strip_prefix("rulesets/") {
                if let Some((id, "evaluate")) = id_part.split_once('/') {
                    if !id.is_empty() && !id.contains('/') && *method == Method::POST {
                        return Some((ds.to_string(), Op::Read));
                    }
                    return None;
                }
                if !id_part.is_empty() && !id_part.contains('/') {
                    return match *method {
                        Method::GET => Some((ds.to_string(), Op::Read)),
                        Method::PUT | Method::DELETE => Some((ds.to_string(), Op::Write)),
                        _ => None,
                    };
                }
                return None;
            }
        }
    }
    // 非数据集面：服务级 → Admin（dataset = "*" 通配键）
    if path == "/$/server"
        || path == "/$/ready"
        || path == "/$/metrics"
        || path == "/$/neurosym/models"
        || path == "/$/cluster/status"
        || path == "/$/cluster/members"
        || path == "/ui"
        || path.starts_with("/ui/")
    {
        return Some(("*".to_string(), Op::Admin));
    }
    let rest = path.strip_prefix("/dataset/")?;
    let (ds, sub) = rest.split_once('/')?;
    if ds.is_empty() || ds == "$" {
        return None; // /dataset/$/ping 已在豁免面；其余 $ 字面段未知 = 拒
    }
    match sub {
        "query" | "sparql" | "export" => Some((ds.to_string(), Op::Read)),
        "service-description" if method == Method::GET || method == Method::HEAD => {
            Some((ds.to_string(), Op::Read))
        }
        "update" => Some((ds.to_string(), Op::Write)),
        "data" => Some((
            ds.to_string(),
            if method == Method::GET || method == Method::HEAD {
                Op::Read
            } else {
                Op::Write
            },
        )),
        "shacl" => Some((ds.to_string(), Op::Read)),
        "explain" if *method == Method::GET => Some((ds.to_string(), Op::Read)),
        // 批 CG（CG-ACL-1）：scenario 仅允许精确端点与对应动词；创建/
        // 删除/合并均修改 scenario 注册或主图，GET 是只读面。未知子路径
        // 与其他动词保持 None，避免 scenario/* 通配造成 ACL 越权放行。
        "scenario" if method == Method::GET => Some((ds.to_string(), Op::Read)),
        "scenario" if method == Method::POST || method == Method::DELETE => {
            Some((ds.to_string(), Op::Write))
        }
        "scenario/merge" if method == Method::POST => Some((ds.to_string(), Op::Write)),
        "scenario/list" | "scenario/detail" | "scenario/preview" if method == Method::GET => {
            Some((ds.to_string(), Op::Read))
        }
        "scenario/patch" if method == Method::POST => Some((ds.to_string(), Op::Write)),
        // 批 AO（ADR-AO1）：action 面——GET 列表 Read / POST 提交 Write
        "action" => Some((
            ds.to_string(),
            if method == Method::GET {
                Op::Read
            } else {
                Op::Write
            },
        )),
        // 批 AO（ADR-AO3）：bulk-insert 恒 Write
        "oag/bulk-insert" => Some((ds.to_string(), Op::Write)),
        // 批 CE（批 CD 衍生修复）：EC 区间列举端点 `/ec/intervals`——只读
        // 查询面（GET）归 Read 档。批 CD 登记的产品边界「--acl-file 下
        // /ec/intervals 403」在此清偿：原分类落入末尾 None（fail-closed
        // 未分类面）——本臂补齐（路由面 GET-only，POST 同档无妨：路由
        // 层 405 先行）
        "ec/intervals" => Some((ds.to_string(), Op::Read)),
        // 批 AP（ADR-AP2）：OAG tools 面——GET 发现 + POST 调用均 Read 档
        //（agent 发现/调用面，任务书口径；ActionTool 写委托经 Read 面可达
        // = v2 已知边界——写侧收紧归 v3 工具级 ACL，台账落档）
        "oag/tools" => Some((ds.to_string(), Op::Read)),
        // 批 BX（ADR-BX1）：MCP 端点 POST → Read（与 /oag/tools 一致——
        // thin adapter 包装同一注册表；ActionTool 写穿透 Read 同已知边界）
        "mcp" => Some((ds.to_string(), Op::Read)),
        // 批 BZ（ADR-BZ2）：版本读面——version/pins 三动词恒 Read
        //（钉扎注册表 = 读面管理：pin/release 只持有/释放 MVCC 快照引用，
        // 不改数据内容；写带 version 参数在 update handler 面 400）
        "version" | "pins" => Some((ds.to_string(), Op::Read)),
        // 批 BZ（ADR-BZ4）：在线迁移——高危管理操作（数据重写 + current 翻转），
        // dataset 键 Admin 档（与 /$/datasets 建删库、backup 同从严档先例）
        "migration" => Some((ds.to_string(), Op::Admin)),
        // 批 BZ（ADR-BZ3）：本体版本注册表——GET 列表 Read / POST 注册 Write
        "ontology/versions" => Some((
            ds.to_string(),
            if method == Method::GET {
                Op::Read
            } else {
                Op::Write
            },
        )),
        _ => {
            // 批 CE（P3 #11 回拉③）：/action/revert——撤销写面（高危管理
            // 动作：重写既有数据）归 Admin 档（任务书钉版；与 migration/
            // backup 同从严档先例）；/action/batch——批量提交（逐 action
            // 单事务）归 Write 档（任务书钉版；逐 action 细粒度授权在
            // 中间件层不可见 body——批面 op 档 + 成员 action 级判定归
            // handler 内逐条复核的后续批，台账登记）。两条须在 `action/`
            // 前缀兜底臂之前（否则被吞为普通 action 提交）
            if sub == "action/revert" {
                return Some((ds.to_string(), Op::Admin));
            }
            if sub == "action/batch" {
                return Some((ds.to_string(), Op::Write));
            }
            // 批 AO（ADR-AO1）：/action/{local} 短路径提交（POST 恒 Write——
            // 本地名段任意值皆入 Write 档，fail-closed 无漏网子面）
            if sub.starts_with("action/") {
                return Some((ds.to_string(), Op::Write));
            }
            // 批 AP（ADR-AP2）：/oag/tools/{name} 调用（Read 档——同上注记）
            if sub.starts_with("oag/tools/") {
                return Some((ds.to_string(), Op::Read));
            }
            // 批 BZ（ADR-BZ2）：/pins/{id} 释放（Read 档——同 pins 注记）
            if sub.starts_with("pins/") {
                return Some((ds.to_string(), Op::Read));
            }
            // 批 BW（ADR-BW6）：/agent/* 面——写原语三面（draft/promote/
            // review）恒 Write；会话生命周期与检索面（sessions*/context/
            // proposals 列表）Read；未知 agent 子面 None（fail-closed——
            // spec §6 auth Op 列）。批 BW2（ADR-BW2-3）：append/recall
            // 语义端面移除——memory/append 不再命中写面、memory/recall
            // 不再命中读面，双双落 None = fail-closed 拒
            if let Some(agentsub) = sub.strip_prefix("agent/") {
                return classify_agent_sub(agentsub).map(|op| (ds.to_string(), op));
            }
            None
        }
    }
}

/// 批 BW（ADR-BW6）：agent 子面定档——按子路径（与 method 无关：写动词
/// 路径恒 Write、读面恒 Read——POST sessions open / refresh 归 Read 是
/// spec §6 表钉版：会话表操作非数据写）。批 BW2（ADR-BW2-3）：
/// memory/append + memory/recall 两端面摘除（语义层迁 rena-agent-sdk），
/// 落入末尾 None = fail-closed
fn classify_agent_sub(sub: &str) -> Option<Op> {
    // 写原语：draft / promote submit / review（三写审计面，批 BW2 起
    // append 审计随端点移除）
    if sub == "memory/draft"
        || sub == "promote"
        || (sub.starts_with("proposals/") && sub.ends_with("/review"))
    {
        return Some(Op::Write);
    }
    // 读面：会话生命周期（open/meta/refresh/close）+ 检索（context）
    // + proposals 列表 + 批 BX stream（WS upgrade = GET → Read——邻域查询面）
    if sub == "sessions"
        || sub.starts_with("sessions/")
        || sub == "memory/context"
        || sub == "proposals"
        || sub == "stream"
    {
        return Some(Op::Read);
    }
    None
}

/// 极简 query 参数提取（仅 admin 面 dbName 消费；白名单字符集
/// [A-Za-z0-9_-] 内的值无百分号编码，含编码字符的原始段不会命中任何规则
/// ——fail-closed）。非 URL 解析器（不处理重复键/解码，口径见上）
fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        if let Some(v) = pair.strip_prefix(&format!("{key}=")) {
            let v = v.split('&').next().unwrap_or("");
            return if v.is_empty() {
                None
            } else {
                Some(v.to_string())
            };
        }
    }
    None
}

/// IRI 本地名（最后一个 `#`/`/` 后段）——action_http.rs 私有 `local_name`
/// 同逻辑（跨模块复制 8 行，口径注释互指；actionType 全 IRI 形态的 ACL
/// 判定键与路由解析同源）
fn local_name(iri: &str) -> &str {
    match iri.rfind(['#', '/']) {
        Some(i) => &iri[i + 1..],
        None => iri,
    }
}

/// 批 CE（P3 #11 回拉②）：action submit 路径的 ActionType 本地名提取——
/// - `POST /dataset/{ds}/action/{local}` → Some(local)（`revert`/`batch`
///   保留段除外——静态路由优先，二者不是 ActionType 提交）；
/// - `POST /dataset/{ds}/action?actionType={全 IRI}` → Some（本地名段）
///   （百分号编码的 IRI 段不还原——含编码的全 IRI 形态落 None 回退 op
///   档判定，不放宽不误判；规则面按未编码本地名配置）；
/// - 其余（GET 列表/未知）→ None（调用方回退 op 档判定）。
fn classify_action_local(uri: &Uri, method: &Method) -> Option<String> {
    if method != Method::POST {
        return None;
    }
    let path = uri.path();
    let rest = path.strip_prefix("/dataset/")?;
    let (_ds, sub) = rest.split_once('/')?;
    if let Some(local) = sub.strip_prefix("action/") {
        if local.is_empty() || local == "revert" || local == "batch" || local.contains('/') {
            return None;
        }
        return Some(local.to_string());
    }
    if sub == "action" {
        let iri = query_param(uri.query(), "actionType")?;
        let local = local_name(&iri);
        if local.is_empty() {
            return None;
        }
        return Some(local.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 批 AI（ADR-AI2）单元：classify 全分类面（路径 × 方法 → 档位）
    #[test]
    fn classify_cases() {
        let uri = |p: &str| p.parse::<Uri>().unwrap();
        let get = Method::GET;
        let post = Method::POST;
        // 数据集面
        assert_eq!(
            classify(&uri("/dataset/demo/query"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/sparql"), &post),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/update"), &post),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/data"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/data"), &post),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/shacl"), &post),
            Some(("demo".into(), Op::Read))
        );
        // 批 CG ACL：scenario 端点按准确路径/动词分类；未知子路径和动词
        // 必须保持 fail-closed（不得被 scenario/* 通配吞入）。
        assert_eq!(
            classify(&uri("/dataset/test/scenario"), &get),
            Some(("test".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/test/scenario"), &post),
            Some(("test".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/dataset/test/scenario"), &Method::DELETE),
            Some(("test".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/dataset/test/scenario/merge"), &post),
            Some(("test".into(), Op::Write))
        );
        assert_eq!(classify(&uri("/dataset/test/scenario/merge"), &get), None);
        assert_eq!(classify(&uri("/dataset/test/scenario"), &Method::PUT), None);
        assert_eq!(
            classify(&uri("/dataset/test/scenario"), &Method::PATCH),
            None
        );
        assert_eq!(
            classify(&uri("/dataset/test/scenario/merge"), &Method::DELETE),
            None
        );
        assert_eq!(classify(&uri("/dataset/test/scenario/other"), &post), None);
        // 批 AO（ADR-AO1/AO3）：action 面方法分档 + bulk-insert 恒 Write
        assert_eq!(
            classify(&uri("/dataset/demo/action"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/action"), &post),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/action/UpdateWordCount"), &post),
            Some(("demo".into(), Op::Write))
        );
        // 批 CE（P3 #11 回拉③）：action/revert Admin 档 + action/batch
        // Write 档（静态段优先于 /action/{local} 通配）
        assert_eq!(
            classify(&uri("/dataset/demo/action/revert?exec=urn:x"), &post),
            Some(("demo".into(), Op::Admin))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/action/batch"), &post),
            Some(("demo".into(), Op::Write))
        );
        // 批 CE（批 CD 衍生修复）：ec/intervals 补 Read 分类臂
        assert_eq!(
            classify(&uri("/dataset/demo/ec/intervals"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/oag/bulk-insert"), &post),
            Some(("demo".into(), Op::Write))
        );
        // 批 AP（ADR-AP2）：OAG tools 面——发现 + 调用均 Read 档
        assert_eq!(
            classify(&uri("/dataset/demo/oag/tools"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/oag/tools"), &post),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/oag/tools/search_graph"), &post),
            Some(("demo".into(), Op::Read))
        );
        // 批 BW（ADR-BW6）：agent 面——会话生命周期 + 检索 Read、写原语 Write
        assert_eq!(
            classify(&uri("/dataset/demo/agent/sessions"), &post),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/sessions/s1"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/sessions/s1/refresh"), &post),
            Some(("demo".into(), Op::Read))
        );
        // 批 BW2（ADR-BW2-3）：append/recall 语义端面移除——fail-closed None
        assert_eq!(
            classify(&uri("/dataset/demo/agent/memory/recall"), &post),
            None
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/memory/context"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/proposals"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/memory/append"), &post),
            None
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/memory/draft"), &post),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/promote"), &post),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/agent/proposals/urn:x/review"), &post),
            Some(("demo".into(), Op::Write))
        );
        // 未知 agent 子面 fail-closed
        assert_eq!(classify(&uri("/dataset/demo/agent/unknown"), &get), None);
        // admin 面：dbName 参透传 / 缺席 = "*"
        assert_eq!(
            classify(&uri("/$/datasets?dbName=x&dbType=rena-mem"), &post),
            Some(("x".into(), Op::Admin))
        );
        assert_eq!(
            classify(&uri("/dataset/$/datasets"), &get),
            Some(("*".into(), Op::Admin))
        );
        // 服务级面
        assert_eq!(
            classify(&uri("/$/server"), &get),
            Some(("*".into(), Op::Admin))
        );
        assert_eq!(
            classify(&uri("/$/ready"), &get),
            Some(("*".into(), Op::Admin))
        );
        assert_eq!(
            classify(&uri("/ui/assets/app.js"), &get),
            Some(("*".into(), Op::Admin))
        );
        // 批 BU T4：集群观测/成员变更端点——服务级 Admin（含变更动词）
        assert_eq!(
            classify(&uri("/$/cluster/status"), &get),
            Some(("*".into(), Op::Admin))
        );
        assert_eq!(
            classify(&uri("/$/cluster/members"), &post),
            Some(("*".into(), Op::Admin))
        );
        // Issue #95：自定义 SRL 规则集管理（Read/Write）与只读 explain
        let put = Method::PUT;
        let del = Method::DELETE;
        assert_eq!(
            classify(&uri("/$/datasets/demo/rulesets"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/$/datasets/demo/rulesets"), &post),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/$/datasets/demo/rulesets/r1"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/$/datasets/demo/rulesets/r1"), &put),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/$/datasets/demo/rulesets/r1"), &del),
            Some(("demo".into(), Op::Write))
        );
        assert_eq!(
            classify(&uri("/$/datasets/demo/rulesets/r1/evaluate"), &post),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/$/datasets/demo/rulesets/r1/evaluate"), &get),
            None
        );
        assert_eq!(classify(&uri("/$/datasets/demo/rulesets/a/b"), &get), None);
        assert_eq!(
            classify(
                &uri("/dataset/demo/explain?s=%3Ca%3E&p=%3Cb%3E&o=%3Cc%3E"),
                &get
            ),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(classify(&uri("/dataset/demo/explain"), &post), None);
        let head = Method::HEAD;
        assert_eq!(
            classify(&uri("/dataset/demo/data?default"), &head),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/service-description"), &get),
            Some(("demo".into(), Op::Read))
        );
        assert_eq!(
            classify(&uri("/dataset/demo/service-description"), &post),
            None
        );
        // fail-closed：未知子面 / $ 字面段 / 根路径
        assert_eq!(classify(&uri("/dataset/demo/unknown"), &get), None);
        assert_eq!(classify(&uri("/dataset/$/unknown"), &get), None);
        assert_eq!(classify(&uri("/"), &get), None);
    }

    /// 批 CE（P3 #11 回拉②）单元：classify_action_local 提取面——短路径
    /// 本地名 / 全 IRI query 形态 / revert·batch 保留段排除 / GET 与未知面 None
    #[test]
    fn classify_action_local_cases() {
        let uri = |p: &str| p.parse::<Uri>().unwrap();
        let post = Method::POST;
        let get = Method::GET;
        assert_eq!(
            classify_action_local(&uri("/dataset/demo/action/UpdateWordCount"), &post),
            Some("UpdateWordCount".to_string())
        );
        assert_eq!(
            classify_action_local(
                &uri("/dataset/demo/action?actionType=https://ex.dev/action/Foo"),
                &post
            ),
            Some("Foo".to_string())
        );
        assert_eq!(
            classify_action_local(
                &uri("/dataset/demo/action?actionType=https://ex.dev/ns/Bar"),
                &post
            ),
            Some("Bar".to_string())
        );
        // 主会话核验修正（A4 残留）：未编码 `#` 在 URI 解析中是 fragment
        // 起始符——query 段截断后本地名提取退化为路径尾段（"ns"）；真实
        // 客户端 %23 编码形态按 query_param 不解码 fail-closed 回退 op 档
        //（既有注释口径）——锁定截断行为不放宽
        assert_eq!(
            classify_action_local(
                &uri("/dataset/demo/action?actionType=https://ex.dev/ns#Bar"),
                &post
            ),
            Some("ns".to_string())
        );
        // 保留段排除（静态路由面非 ActionType 提交）
        assert_eq!(
            classify_action_local(&uri("/dataset/demo/action/revert?exec=urn:x"), &post),
            None
        );
        assert_eq!(
            classify_action_local(&uri("/dataset/demo/action/batch"), &post),
            None
        );
        // GET 列表面 / 未知子面 → None（回退 op 档）
        assert_eq!(
            classify_action_local(&uri("/dataset/demo/action/UpdateWordCount"), &get),
            None
        );
        assert_eq!(
            classify_action_local(&uri("/dataset/demo/query"), &post),
            None
        );
    }

    /// 批 AI（ADR-AI2）单元：query_param 提取（含编码字符 fail-closed 形态）
    #[test]
    fn query_param_cases() {
        assert_eq!(
            query_param(Some("dbName=a&dbType=rena-mem"), "dbName"),
            Some("a".into())
        );
        assert_eq!(
            query_param(Some("dbType=rena-mem&dbName=b"), "dbName"),
            Some("b".into())
        );
        assert_eq!(query_param(Some("dbType=rena-mem"), "dbName"), None);
        assert_eq!(query_param(None, "dbName"), None);
        assert_eq!(query_param(Some("dbName="), "dbName"), None);
        // 百分号编码值原样保留 → 不命中白名单规则名 = fail-closed
        assert_eq!(
            query_param(Some("dbName=a%2Fb"), "dbName"),
            Some("a%2Fb".into())
        );
    }

    // ---- 批 BI（日志规范 S1/S2，RENA-ARCH-002）：安全边界 WARN 行为锁 ----

    /// 恒拒策略（401 面）
    struct DenyAll;
    impl AuthPolicy for DenyAll {
        fn verify(&self, _headers: &HeaderMap) -> Result<(), String> {
            Err("bad credentials".to_string())
        }
    }

    /// 恒过认证（注入固定身份——ACL 面前置）
    struct AllowUser;
    impl AuthPolicy for AllowUser {
        fn verify(&self, _headers: &HeaderMap) -> Result<(), String> {
            Ok(())
        }
        fn authenticate(&self, _headers: &HeaderMap) -> Result<VerifiedUser, String> {
            Ok(VerifiedUser {
                tenant: "default".into(),
                user: "alice".into(),
            })
        }
    }

    /// 恒拒 ACL（已认证但无授权——reason=no_match 形态）
    struct DenyAllAcl;
    impl AclPolicy for DenyAllAcl {
        fn authorize(&self, _t: &str, _u: &str, _d: &str, _op: Op) -> bool {
            false
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    fn http_req(method: &str, uri: &str) -> Request<axum::body::Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    /// LOG-003（规范 S1）：401 认证拒绝 WARN——method/path/reason 留档
    ///（撞库/爆破第一观测点）+ 边界纳入 requests_total 记账（原双盲补记）
    #[test]
    fn log003_auth_401_warn_and_metric() {
        use tower::ServiceExt;
        // 指标断言：进程级共享 handle 的 render 差分（本测试文件内唯一触
        // 该 series 的测试——无并发互扰）
        let handle = crate::observability::shared_prometheus_handle();
        let line = |s: &str| {
            s.lines()
                .find(|l| {
                    l.starts_with(
                        "rena_http_requests_total{endpoint=\"query\",status_class=\"4xx\"}",
                    )
                })
                .and_then(|l| l.rsplit(' ').next())
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0)
        };
        let before = line(&handle.render());
        let rt = rt();
        let (status, logs) = crate::observability::test_capture::with_capture(|| {
            let policy: std::sync::Arc<dyn AuthPolicy> = std::sync::Arc::new(DenyAll);
            let app = axum::Router::new()
                .route("/dataset/ds/query", axum::routing::get(|| async { "ok" }))
                .layer(axum::middleware::from_fn_with_state(
                    policy,
                    auth_middleware,
                ));
            let resp = rt
                .block_on(async { app.oneshot(http_req("GET", "/dataset/ds/query")).await })
                .unwrap();
            resp.status()
        });
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("auth 拒绝（401）"), "{logs}");
        assert!(logs.contains("method=GET"), "{logs}");
        assert!(logs.contains("path=/dataset/ds/query"), "{logs}");
        assert!(logs.contains("reason=bad credentials"), "{logs}");
        assert!(
            !logs.contains("WWW-Authenticate"),
            "日志面不改变响应行为（挑战头在响应不在日志）：{logs}"
        );
        let after = line(&handle.render());
        assert_eq!(after, before + 1, "401 应纳入 requests_total 记账");
    }

    /// LOG-004（规范 S2）：ACL 403 拒绝 WARN——user/tenant/ds/op/reason=no_match
    /// 留档（已认证无授权形态）；无身份前置形态 reason=no_identity
    #[test]
    fn log004_acl_403_warn() {
        use tower::ServiceExt;
        let rt = rt();
        // 已认证但 ACL 拒绝 → reason=no_match + user/tenant 字段
        let (status, logs) = crate::observability::test_capture::with_capture(|| {
            let auth: std::sync::Arc<dyn AuthPolicy> = std::sync::Arc::new(AllowUser);
            let acl: std::sync::Arc<dyn AclPolicy> = std::sync::Arc::new(DenyAllAcl);
            let app = axum::Router::new()
                .route("/dataset/ds/data", axum::routing::get(|| async { "ok" }))
                .layer(axum::middleware::from_fn_with_state(acl, acl_middleware))
                .layer(axum::middleware::from_fn_with_state(auth, auth_middleware));
            let resp = rt
                .block_on(async { app.oneshot(http_req("GET", "/dataset/ds/data")).await })
                .unwrap();
            resp.status()
        });
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(logs.contains("ACL 拒绝（403）"), "{logs}");
        assert!(logs.contains("user=alice"), "{logs}");
        assert!(logs.contains("tenant=default"), "{logs}");
        assert!(logs.contains("ds=ds"), "{logs}");
        assert!(logs.contains("op=Read"), "{logs}");
        assert!(logs.contains("reason=\"no_match\""), "{logs}");
        // 无身份前置（auth 缺席）→ reason=no_identity
        let (status, logs) = crate::observability::test_capture::with_capture(|| {
            let acl: std::sync::Arc<dyn AclPolicy> = std::sync::Arc::new(DenyAllAcl);
            let app = axum::Router::new()
                .route("/dataset/ds/data", axum::routing::get(|| async { "ok" }))
                .layer(axum::middleware::from_fn_with_state(acl, acl_middleware));
            let resp = rt
                .block_on(async { app.oneshot(http_req("GET", "/dataset/ds/data")).await })
                .unwrap();
            resp.status()
        });
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(logs.contains("reason=\"no_identity\""), "{logs}");
    }
}
