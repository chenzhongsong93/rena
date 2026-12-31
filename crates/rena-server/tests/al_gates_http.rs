//! 覆盖:测试设计批 AL 段 INT-1xx（rena-server 续批：速率限制 + 租户级 ACL，
//! ADR-AL1/AL2）集成锁。
//!
//! INT-143：限流超限 429 + Retry-After；
//! INT-144：窗口滑动跨窗放行（小窗口注入——主窗 + 突发窗两面）；
//! INT-145：per-用户与 per-IP 双 key（认证用户独立桶 / 未认证爆破面
//! 401 前被限）；
//! INT-146：探活豁免（/$/health、/$/ping、/dataset/$/ping 不受限流）；
//! INT-147：租户 ACL 同名用户跨租户隔离（t1:u 允许、t2:u 拒）；
//! INT-148：无租户段规则 default 租户零退化（批 AI INT-136 行为回归锚）。
//! 限流器单元（MAL1~4）在 rena-server/src/rate_limit.rs；租户 ACL 语法
//! 单元在 src/acl.rs；三段 auth-file CLI 装配 e2e（INT-149）在
//! rena/tests/al_e2e.rs。

use rena_fuseki::build_router_full_with_gates;
use rena_server::{BasicAuthUsers, DatasetAcl, RateLimiter};
use rena_storage::MemoryDataset;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// 进程内 HTTP 服务（isolation_http.rs 同款 + connect info——IP 层限流键
/// 需 RemoteAddr；NO_PROXY 内建守卫：Windows 系统代理劫持 127.0.0.1 → 502）
async fn spawn(app: axum::Router) -> String {
    if std::env::var("NO_PROXY").is_err() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let make = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move {
        axum::serve(listener, make).await.unwrap();
    });
    format!("http://{addr}")
}

/// 弱参数 PHC 夹具（m=64 KiB/t=1/p=1 固定盐确定性——校验 ~几十 µs，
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

/// 装配基座：双库（default/demo）+ 三门可选（auth/acl/rate）
fn app_gates(
    auth: Option<BasicAuthUsers>,
    acl_rules: Option<&str>,
    rate: Option<Arc<RateLimiter>>,
) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    datasets.insert("demo".to_string(), MemoryDataset::new(1));
    let acl = acl_rules.map(|rules| {
        Arc::new(DatasetAcl::parse(rules).expect("测试规则表合法"))
            as Arc<dyn rena_fuseki::auth::AclPolicy>
    });
    build_router_full_with_gates(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        auth.map(|a| Arc::new(a) as Arc<dyn rena_fuseki::auth::AuthPolicy>),
        None,
        acl,
        rate.map(|r| r as Arc<dyn rena_fuseki::rate_limit::RateLimitPolicy>),
    )
}

/// ASK 查询请求（GET 形态——URL 参数免 body/CT 组合噪声）
fn ask(base: &str, ds: &str) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .get(format!("{base}/dataset/{ds}/query"))
        .query(&[("query", "ASK { ?s ?p ?o }")])
}

// 覆盖：测试设计批 AL 段 INT-143（限流超限 429 + Retry-After：N/min 放行
// N 次后第 N+1 次 429，Retry-After 头可解析且 ≥ 1 秒）
#[tokio::test]
async fn int143_rate_limit_429_with_retry_after() {
    let base = spawn(app_gates(
        None,
        None,
        Some(Arc::new(RateLimiter::per_minute(3, 3).unwrap())),
    ))
    .await;
    for i in 1..=3 {
        let resp = ask(&base, "default").send().await.unwrap();
        assert_eq!(resp.status(), 200, "第 {i} 次放行");
    }
    let resp = ask(&base, "default").send().await.unwrap();
    assert_eq!(resp.status(), 429, "第 4 次超限 429");
    let retry = resp
        .headers()
        .get("Retry-After")
        .expect("429 须带 Retry-After")
        .to_str()
        .unwrap()
        .parse::<u64>()
        .expect("Retry-After 为秒数");
    assert!(retry >= 1, "Retry-After ≥ 1 秒（收到 {retry}）");
}

// 覆盖：测试设计批 AL 段 INT-144（窗口滑动跨窗放行——小窗口注入：主窗
// 200ms 耗尽→429→睡 250ms 滑出恢复；突发窗 80ms 独立绑定恢复）
#[tokio::test]
async fn int144_sliding_window_cross_window_recovery() {
    // 主窗面：2 次/200ms——耗尽后跨窗（250ms）恢复
    let base = spawn(app_gates(
        None,
        None,
        Some(Arc::new(
            RateLimiter::with_windows(2, Duration::from_millis(200), 2, Duration::from_millis(50))
                .unwrap(),
        )),
    ))
    .await;
    assert_eq!(ask(&base, "default").send().await.unwrap().status(), 200);
    assert_eq!(ask(&base, "default").send().await.unwrap().status(), 200);
    assert_eq!(
        ask(&base, "default").send().await.unwrap().status(),
        429,
        "主窗耗尽 429"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        ask(&base, "default").send().await.unwrap().status(),
        200,
        "跨窗后放行恢复（时刻滑出主窗）"
    );
    // 突发窗面：主窗 10 次/5s 余量充足，突发 2 次/80ms 先行拦再恢复
    let base = spawn(app_gates(
        None,
        None,
        Some(Arc::new(
            RateLimiter::with_windows(10, Duration::from_secs(5), 2, Duration::from_millis(80))
                .unwrap(),
        )),
    ))
    .await;
    assert_eq!(ask(&base, "default").send().await.unwrap().status(), 200);
    assert_eq!(ask(&base, "default").send().await.unwrap().status(), 200);
    assert_eq!(
        ask(&base, "default").send().await.unwrap().status(),
        429,
        "突发窗拦（主窗 10 次未到）"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        ask(&base, "default").send().await.unwrap().status(),
        200,
        "突发窗滑过恢复"
    );
}

// 覆盖：测试设计批 AL 段 INT-145（per-用户与 per-IP 双 key：认证用户按
// 租户+用户独立计量——alice 耗尽 429 而 bob 不受牵连；未认证爆破面在
// 401 前被 IP 层限——先 401 后 429）
#[tokio::test]
async fn int145_per_user_and_per_ip_dual_keys() {
    let auth = BasicAuthUsers::from_pairs(&[
        ("alice".to_string(), "a".to_string()),
        ("bob".to_string(), "b".to_string()),
    ]);
    let base = spawn(app_gates(
        Some(auth),
        None,
        Some(Arc::new(RateLimiter::per_minute(2, 2).unwrap())),
    ))
    .await;
    // alice 专属桶：2 次放行 → 第 3 次 429
    for i in 1..=2 {
        let resp = ask(&base, "default")
            .basic_auth("alice", Some("a"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "alice 第 {i} 次（认证流量走用户桶）");
    }
    let resp = ask(&base, "default")
        .basic_auth("alice", Some("a"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 429, "alice 桶耗尽 429");
    // bob 独立桶不受牵连（同 IP——认证流量不计 IP 桶，ADR-AL1 记账口径）
    let resp = ask(&base, "default")
        .basic_auth("bob", Some("b"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "bob 独立桶放行");
    // 未认证爆破面：先 401（argon2 前的 IP 层记账）×2 → 第 3 次 429
    //（IP 层在 auth 之外，超限即预拦——不进 argon2）
    for i in 1..=2 {
        let resp = ask(&base, "default").send().await.unwrap();
        assert_eq!(resp.status(), 401, "未认证第 {i} 次 401（IP 桶记账）");
    }
    let resp = ask(&base, "default").send().await.unwrap();
    assert_eq!(resp.status(), 429, "未认证第 3 次被 IP 层 429（401 前）");
}

// 覆盖：测试设计批 AL 段 INT-146（探活豁免：业务面限流耗尽后三探活端点
// 仍 200——探活不被限流打死，与 auth/ACL 豁免同清单）
#[tokio::test]
async fn int146_probe_endpoints_exempt_from_rate_limit() {
    let base = spawn(app_gates(
        None,
        None,
        Some(Arc::new(RateLimiter::per_minute(1, 1).unwrap())),
    ))
    .await;
    // 业务面：1 次放行后耗尽
    assert_eq!(ask(&base, "default").send().await.unwrap().status(), 200);
    assert_eq!(ask(&base, "default").send().await.unwrap().status(), 429);
    // 探活三端点不受限（无凭证、限流最严态）
    for path in ["/$/health", "/$/ping", "/dataset/$/ping"] {
        let resp = reqwest::Client::new()
            .get(format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "探活豁免（业务面已 429）：{path}");
    }
}

// 覆盖：测试设计批 AL 段 INT-147（租户 ACL 同名用户跨租户隔离：t1:u 与
// t2:u 同名不同密——t1 密码落 t1 租户放行，t2 密码落 t2 租户被拒 403）
#[tokio::test]
async fn int147_tenant_acl_same_user_isolation() {
    let auth = BasicAuthUsers::from_hashed_triples(&[
        (
            "t1".to_string(),
            "u".to_string(),
            weak_phc("pw-t1", b"t1-salt-16bytes"),
        ),
        (
            "t2".to_string(),
            "u".to_string(),
            weak_phc("pw-t2", b"t2-salt-16bytes"),
        ),
    ])
    .expect("三段装载");
    // 仅 t1 租户的 u 获授权（t2:u 无规则 = fail-closed）
    let rules = "t1:u=demo,r\n";
    let base = spawn(app_gates(Some(auth), Some(rules), None)).await;
    let resp = ask(&base, "demo")
        .basic_auth("u", Some("pw-t1"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "t1:u 命中 t1:u=demo,r 放行");
    let resp = ask(&base, "demo")
        .basic_auth("u", Some("pw-t2"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "t2:u 跨租户不命中（fail-closed 403 非 401——认证已过）"
    );
    // 对照：t1:u 在他库（default）无规则 = 403
    let resp = ask(&base, "default")
        .basic_auth("u", Some("pw-t1"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "t1:u 他库 fail-closed");
}

// 覆盖：测试设计批 AL 段 INT-148（无租户段规则 default 租户零退化——
// 批 AI INT-136 行为回归锚：两段规则 + 明文用户（恒 default 租户）下
// r 档读放行写拒 / rw 档写放行 / 他库拒，行为逐字不变）
#[tokio::test]
async fn int148_no_tenant_rules_default_tenant_no_regression() {
    let auth = BasicAuthUsers::from_pairs(&[
        ("alice".to_string(), "a".to_string()),
        ("bob".to_string(), "b".to_string()),
        ("carol".to_string(), "c".to_string()),
    ]);
    let rules = "alice=*,rwa\nbob=demo,rw\ncarol=demo,r\n";
    let base = spawn(app_gates(Some(auth), Some(rules), None)).await;
    let client = reqwest::Client::new();
    // carol（demo,r）：读放行 / 写拒（GSP POST 403）/ 他库拒
    let resp = ask(&base, "demo")
        .basic_auth("carol", Some("c"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "carol 读 demo 放行（批 AI 行为）");
    let resp = client
        .post(format!("{base}/dataset/demo/data?default"))
        .basic_auth("carol", Some("c"))
        .header("Content-Type", "text/turtle")
        .body("<urn:x:1> <urn:x:2> <urn:x:3> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "carol 写 demo 拒（r 档——批 AI 行为）");
    let resp = ask(&base, "default")
        .basic_auth("carol", Some("c"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "carol 读 default 拒（未匹配）");
    // bob（demo,rw）对照：写放行 / alice（*,rwa）：写放行
    for (u, p) in [("bob", "b"), ("alice", "a")] {
        let resp = client
            .post(format!("{base}/dataset/demo/data?default"))
            .basic_auth(u, Some(p))
            .header("Content-Type", "text/turtle")
            .body("<urn:y:1> <urn:y:2> <urn:y:3> .")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{u} 写 demo 放行（批 AI 行为）");
    }
}
