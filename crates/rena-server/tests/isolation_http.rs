//! 批 AI（rena-server 三级隔离续批：凭证哈希 + per-dataset ACL，ADR-AI1/AI2）
//! 集成锁。
//!
//! INT-133：argon2id 哈希面对/错凭证（对 200 / 错 401）；
//! INT-136：ACL 读允许写拒绝（r 档 query 放行、GSP 写 403）；
//! INT-137：ACL fail-closed（未匹配用户拒 + 无 auth 前置全 403）；
//! INT-138：ACL admin 面 Admin 档（/$/datasets 建/列 + /$/server 服务级面）；
//! INT-139：探活豁免不受 ACL 拦（空规则表最严态仍开放）。
//! 哈希等时防枚举（INT-134）与 ACL 语法（MAI3~5）在 rena-server 单元锁；
//! CLI 装配面（INT-135）与 TLS e2e（INT-140）在 rena/tests/isolation_e2e.rs。

use rena_fuseki::build_router_full_with_acl;
use rena_server::{BasicAuthUsers, DatasetAcl};
use rena_storage::MemoryDataset;
use std::collections::HashMap;
use std::sync::Arc;

/// 进程内 HTTP 服务（rena-fuseki tests/common::spawn 同款——NO_PROXY 内建守卫：
/// Windows 系统代理劫持 127.0.0.1 → 502，批 S2 收口形态）
async fn spawn(app: axum::Router) -> String {
    if std::env::var("NO_PROXY").is_err() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// 弱参数 PHC 夹具（m=64 KiB/t=1/p=1，固定盐确定性——校验 ~几十 µs，
/// 测试面加速；参数藏在 PHC 串内即校验参数，ADR-AI1）
fn weak_phc(password: &str, salt: &[u8]) -> String {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(64, 1, 1, None).unwrap();
    let salt = SaltString::encode_b64(salt).unwrap();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string()
}

/// 双库（default/demo）+ mem 工厂 + 认证 + 可选 ACL 装配
fn app_with(auth: BasicAuthUsers, acl_rules: Option<&str>) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    datasets.insert("demo".to_string(), MemoryDataset::new(1));
    let factory = Arc::new(
        |db_type: &str, _name: &str| -> Result<MemoryDataset, String> {
            if db_type != "rena-mem" {
                return Err(format!(
                    "本进程引擎为 memory，dbType 仅接受 rena-mem（收到 {db_type}）"
                ));
            }
            Ok(MemoryDataset::new(1))
        },
    );
    let acl = acl_rules.map(|rules| {
        Arc::new(DatasetAcl::parse(rules).expect("测试规则表合法"))
            as Arc<dyn rena_fuseki::auth::AclPolicy>
    });
    build_router_full_with_acl(
        datasets,
        Vec::new(),
        Default::default(),
        Some(factory),
        false,
        Some(Arc::new(auth)),
        None,
        acl,
    )
}

/// INT-133 专用：argon2id 哈希认证（无 ACL）
async fn hashed_auth_base() -> String {
    let auth = BasicAuthUsers::from_hashed_triples(&[
        (
            "default".to_string(),
            "admin".to_string(),
            weak_phc("s3cret", b"admin-salt-16byt"),
        ),
        (
            "default".to_string(),
            "reader".to_string(),
            weak_phc("r1", b"reader-salt-16by"),
        ),
    ])
    .expect("哈希装载");
    spawn(app_with(auth, None)).await
}

/// ACL 测试基座：三用户（alice=*,rwa / bob=demo,rw / carol=demo,r）明文
/// 认证（快路径——ACL 面 latency 形态无关）+ demo 预置一条数据（alice 写）
async fn acl_base() -> String {
    let auth = BasicAuthUsers::from_pairs(&[
        ("alice".to_string(), "a".to_string()),
        ("bob".to_string(), "b".to_string()),
        ("carol".to_string(), "c".to_string()),
    ]);
    let rules = "alice=*,rwa\nbob=demo,rw\ncarol=demo,r\n";
    let base = spawn(app_with(auth, Some(rules))).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/demo/data?default"))
        .basic_auth("alice", Some("a"))
        .header("Content-Type", "text/turtle")
        .body("<urn:a:1> <urn:b:1> <urn:c:1> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "预置数据（alice rwa 写 demo）");
    base
}

// 覆盖：测试设计批 AI 段 INT-133（argon2id 哈希对：对凭证 200 / 错密码与
// 未知用户 401——HTTP 面全链）
#[tokio::test]
async fn int133_hashed_credentials_pass_and_fail_401() {
    let base = hashed_auth_base().await;
    let client = reqwest::Client::new();
    // 对凭证（两用户）
    for (u, p) in [("admin", "s3cret"), ("reader", "r1")] {
        let resp = client
            .post(format!("{base}/dataset/default/query"))
            .basic_auth(u, Some(p))
            .header("Content-Type", "application/sparql-query")
            .body("ASK { ?s ?p ?o }")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "哈希对凭证放行（{u}）");
    }
    // 错密码 / 未知用户 / 无凭证 → 401
    for (u, p) in [("admin", "wrong"), ("ghost", "s3cret")] {
        let resp = client
            .post(format!("{base}/dataset/default/query"))
            .basic_auth(u, Some(p))
            .header("Content-Type", "application/sparql-query")
            .body("ASK { ?s ?p ?o }")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "哈希面拒（{u}:{p}）");
    }
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "无凭证 401");
}

// 覆盖：测试设计批 AI 段 INT-136（ACL 读允许写拒绝：r 档 query/GSP GET
// 放行、GSP POST 写 403；rw 档对照写放行）
#[tokio::test]
async fn int136_acl_read_allow_write_deny() {
    let base = acl_base().await;
    let client = reqwest::Client::new();
    // carol（demo,r）：读放行
    let resp = client
        .post(format!("{base}/dataset/demo/query"))
        .basic_auth("carol", Some("c"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "carol 读 demo 放行");
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["c"]["value"]
            .as_str()
            .unwrap(),
        "1",
        "预置数据可见"
    );
    // carol：写拒（GSP POST 写面 403）
    let resp = client
        .post(format!("{base}/dataset/demo/data?default"))
        .basic_auth("carol", Some("c"))
        .header("Content-Type", "text/turtle")
        .body("<urn:x:1> <urn:x:2> <urn:x:3> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "carol 写 demo 拒（r 档）");
    // carol：他库（default）读也拒（demo 外未匹配 = fail-closed）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .basic_auth("carol", Some("c"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "carol 读 default 拒（未匹配）");
    // bob（demo,rw）对照：写放行
    let resp = client
        .post(format!("{base}/dataset/demo/data?default"))
        .basic_auth("bob", Some("b"))
        .header("Content-Type", "text/turtle")
        .body("<urn:y:1> <urn:y:2> <urn:y:3> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "bob 写 demo 放行（rw 档）");
}

// 覆盖：测试设计批 AI 段 INT-137（ACL fail-closed：认证先行——非用户集
// 401 不见 ACL；未知子面 403 非 404；ACL 装配而 auth 缺席 = 全 403 防御态）
#[tokio::test]
async fn int137_acl_fail_closed_unmatched_and_no_auth() {
    let base = acl_base().await;
    let client = reqwest::Client::new();
    // 认证层先于 ACL：非用户集成员恒 401（ACL 层不可达——不泄漏授权信息
    // 给未认证方）
    let resp = client
        .post(format!("{base}/dataset/demo/query"))
        .basic_auth("eve", Some("does-not-matter"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "eve 非用户集成员——认证层先拒 401");
    // 未知子面 fail-closed：403（ACL 层拒，不透传 404 路由信息）
    let resp = client
        .post(format!("{base}/dataset/demo/unknown-sub"))
        .basic_auth("carol", Some("c"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "未知子面 fail-closed 403（非 404）");
    // 防御态：ACL 在场而 auth 缺席（库级误装配）→ VerifiedUser 恒缺席 →
    // 全 403（探活豁免除外）；CLI 装配面有 fail-fast 预拦截，此为第二道防线
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let acl_only = build_router_full_with_acl(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        None,
        None,
        Some(Arc::new(DatasetAcl::from_rules(vec![(
            None,
            None,
            None,
            rena_fuseki::auth::Op::Admin,
        )]))),
    );
    let base2 = spawn(acl_only).await;
    let resp = client
        .post(format!("{base2}/dataset/default/query"))
        .basic_auth("anyone", Some("x"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "ACL 无 auth 前置 = 恒 403（*=*,rwa 也不放行）"
    );
}

// 覆盖：测试设计批 AI 段 INT-138（admin 面 Admin 档：/$/datasets 建/列与
// 服务级面 /$/server 归 Admin；rw/r 档拒）
#[tokio::test]
async fn int138_acl_admin_surface_admin_tier() {
    let base = acl_base().await;
    let client = reqwest::Client::new();
    // bob（demo,rw）：admin 面建库 403（Admin 档）——dbName=made-by-bob 未匹配
    let resp = client
        .post(format!(
            "{base}/$/datasets?dbName=made-by-bob&dbType=rena-mem"
        ))
        .basic_auth("bob", Some("b"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "bob 建库拒（Admin 档未达）");
    // 服务级面（/$/server）= Admin：bob 拒 / alice（*,rwa）放行
    let resp = client
        .get(format!("{base}/$/server"))
        .basic_auth("bob", Some("b"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "bob 访问 /$/server 拒（Admin 档）");
    let resp = client
        .get(format!("{base}/$/server"))
        .basic_auth("alice", Some("a"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "alice（*,rwa）/$/server 放行");
    // alice（*,rwa）建库贯通（Admin 档 + 通配命中；mem 工厂 → 200）
    let resp = client
        .post(format!(
            "{base}/$/datasets?dbName=made-by-alice&dbType=rena-mem"
        ))
        .basic_auth("alice", Some("a"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "alice（*,rwa）建库放行");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["name"], "made-by-alice", "到达业务层（非 403 挡截）");
}

// 覆盖：测试设计批 AI 段 INT-139（探活豁免不受 ACL 拦：空规则表最严态
// 下 /$/health、/$/ping、/dataset/$/ping 无凭证 200；对照业务面 403）
#[tokio::test]
async fn int139_probe_endpoints_exempt_from_acl() {
    // 最严态：空规则表（无任何授权——一切业务面 403）
    let auth = BasicAuthUsers::from_pairs(&[("admin".to_string(), "p".to_string())]);
    let base = spawn(app_with(auth, Some("# 空\n\n"))).await;
    let client = reqwest::Client::new();
    for path in ["/$/health", "/$/ping", "/dataset/$/ping"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "探活豁免（无凭证 + 空 ACL）：{path}");
    }
    // 对照：业务面最严态 403（认证过后授权拒）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .basic_auth("admin", Some("p"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "空规则表业务面全拒（fail-closed）");
}
