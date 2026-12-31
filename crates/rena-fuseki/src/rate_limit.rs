//! 速率限制中间件挂层（批 AL ADR-AL1）：双层键控限流——
//! IP 层（auth 之外）+ 用户层（auth 之内）。
//!
//! **层位裁决（ADR-AL1）**：限流层挂在 CORS 之内、auth 之外/之内双位——
//! 请求链 `CORS → ip 限流 → auth → user 限流 → ACL → trace → handler`：
//! - CORS 最外不变（批 AF ADR-AF3）：预检 OPTIONS 由 CorsLayer 直接短路
//!   应答，**结构性不进限流**——「预检 OPTIONS 不应被限流饿死」由层位
//!   保证而非豁免表；且 429 响应经 CORS 层补跨域头（浏览器客户端可读）；
//! - ip 层在 auth 之外：**被 401 前的探活与攻击面也要限**——未认证/错凭证
//!   请求（密码爆破面）在进入 argon2 校验前即被 429 拦截；
//! - user 层在 auth 之内：认证成功后按 `VerifiedUser`（租户+用户）计量。
//!
//! **记账口径（ADR-AL1）**：认证成功的请求只计用户桶——ip 层先预记账
//! （`hit` 原子判定+记录），响应非 401（认证已过）即 `refund` 退还；仅
//! 401 产生的请求在 ip 桶（键 `ip:{addr}`）留痕。VerifiedUser 缺席（auth
//! 未装配/第三方 verify-only 策略）时 user 层以 `noauth:{addr}` 兜底计量
//! （key 维度：认证用户名优先，无认证取 RemoteAddr）。**两桶分命名空间
//! 是硬要求**：同键下单请求双 hit（ip 层 + user 层）在 limit 饱和边缘
//! 互扰——第二 hit 见到第一 hit 的在窗记录即误拒（refund 只回滚记账、
//! 不回滚已作出的判定）；分键后各桶每请求恰一笔。并发突发下预记账窗口
//! 内可短暂超出限额（有界——被拒请求不记账，ADR 注记）。
//!
//! 豁免面与 auth/ACL 同一清单（/$/health、/$/ping、/dataset/$/ping——
//! 探活不被限流打死，健康检查恒可达）。
//!
//! 策略实现（滑动窗口日志限流器）在 rena-server（rena-server → rena-fuseki
//! 依赖方向，与 AuthPolicy/AclPolicy 同构）；本模块只含 trait + 中间件。
//! ConnectInfo 缺席（服务未经 into_make_service_with_connect_info 构建）时
//! IP 层跳过（fail-open：限流为可用性护栏，非安全边界；CLI 装配面已恒接
//! connect info）。

use crate::auth::{is_exempt, VerifiedUser};
use crate::observability::{record_boundary_rejection, sanitize_log_text};
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 限流策略：记账并判定（批 AL ADR-AL1）。`hit` = 原子「记录一次 + 判定
/// 放行」（Ok 返回记账令牌——Instant，供 refund 精确退还；Err = 超限 +
/// 距下次放行的等待时长）；`refund` = 退还一笔记账（ip 层认证成功路径）。
/// 实现侧：rena-server RateLimiter（滑动窗口日志）
pub trait RateLimitPolicy: Send + Sync {
    fn hit(&self, key: &str) -> Result<Instant, Duration>;
    fn refund(&self, key: &str, at: Instant);
}

/// 429 响应（RFC 6585 + Retry-After 秒数向上取整、下界 1——亚秒等待也
/// 诚实告知至少 1s，客户端不至立即重试打转）
fn too_many_requests(wait: Duration) -> Response {
    let secs = wait.as_secs() + u64::from(wait.subsec_millis() > 0);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, secs.max(1).to_string())],
        "rate limit exceeded",
    )
        .into_response()
}

/// 批 BI（日志规范 S3）：限流触发 WARN（layer/key/retry_after_ms + method/
/// path）+ 边界补记账。攻击流量下逐条 WARN 量大属预期——「正在被攻击」
/// 本身就是价值；运维可 RUST_LOG 定向降档（规范 §5.5 逃生门）。本层在
/// trace 层之外，字段显式携带
fn log_rate_limited(
    layer: &'static str,
    key: &str,
    wait: Duration,
    req: &Request<axum::body::Body>,
) {
    tracing::warn!(
        layer,
        key = %sanitize_log_text(key, 128),
        method = %req.method(),
        path = %sanitize_log_text(req.uri().path(), 128),
        retry_after_ms = wait.as_millis() as u64,
        "限流触发（429）"
    );
    record_boundary_rejection(req.uri().path());
}

/// IP 层限流中间件（批 AL ADR-AL1）：auth 之外——未认证/错凭证请求的
/// 爆破面在 argon2 之前被拦。记账口径：hit 预记账 → 内层响应非 401
/// （认证已过）即 refund——认证流量归用户层计量，ip 桶只留 401 痕迹
pub async fn ip_rate_limit_middleware(
    State(policy): State<Arc<dyn RateLimitPolicy>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if is_exempt(req.uri().path()) {
        return next.run(req).await;
    }
    let Some(ip) = crate::observability::remote_ip(&req) else {
        return next.run(req).await; // 无 connect info：fail-open（模块注释）
    };
    let key = format!("ip:{ip}");
    match policy.hit(&key) {
        Err(wait) => {
            log_rate_limited("ip", &key, wait, &req);
            too_many_requests(wait)
        }
        Ok(at) => {
            let resp = next.run(req).await;
            // 非 401 = 认证已过（或 auth 未装配但业务响应）——退还 ip 桶
            // 记账，该请求由 user 层计量；限流自身 429 同样退还（user 层已计）
            if resp.status() != StatusCode::UNAUTHORIZED {
                policy.refund(&key, at);
            }
            resp
        }
    }
}

/// 用户层限流中间件（批 AL ADR-AL1）：auth 之内、ACL 之前——key =
/// `u:{tenant}:{user}`（VerifiedUser，租户维度隔离——同名用户跨租户独立
/// 桶）；VerifiedUser 缺席（auth 未装配/第三方 verify-only 策略）以
/// `noauth:{RemoteAddr}` 兜底计量（**与 ip 层的 `ip:` 桶分命名空间**——
/// 同键双 hit 互扰见模块注释；connect info 也缺席则跳过 fail-open）
pub async fn user_rate_limit_middleware(
    State(policy): State<Arc<dyn RateLimitPolicy>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if is_exempt(req.uri().path()) {
        return next.run(req).await;
    }
    let key = match req.extensions().get::<VerifiedUser>() {
        Some(vu) => format!("u:{}:{}", vu.tenant, vu.user),
        None => {
            let Some(ip) = crate::observability::remote_ip(&req) else {
                return next.run(req).await;
            };
            format!("noauth:{ip}")
        }
    };
    match policy.hit(&key) {
        Err(wait) => {
            log_rate_limited("user", &key, wait, &req);
            too_many_requests(wait)
        }
        Ok(_) => next.run(req).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::VerifiedUser;
    use tower::ServiceExt;

    /// 恒拒限流策略（每 hit 皆超限）
    struct DenyLimit;
    impl RateLimitPolicy for DenyLimit {
        fn hit(&self, _key: &str) -> Result<Instant, Duration> {
            Err(Duration::from_millis(2500))
        }
        fn refund(&self, _key: &str, _at: Instant) {}
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    fn req_with_ip(uri: &str) -> Request<axum::body::Body> {
        axum::http::Request::builder()
            .method("GET")
            .uri(uri)
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                55555,
            ))))
            .body(axum::body::Body::empty())
            .unwrap()
    }

    /// LOG-005（规范 S3，RENA-ARCH-002）：限流触发 WARN——layer/key/method/
    /// path/retry_after_ms 留档 + 429 响应形态回归（Retry-After ≥1s）
    #[test]
    fn log005_rate_limit_429_warn() {
        let policy: Arc<dyn RateLimitPolicy> = Arc::new(DenyLimit);
        // ip 层（auth 之外——键 ip:{addr}）
        let rt = rt();
        let ((status, retry_after), logs) =
            crate::observability::test_capture::with_capture(|| {
                let app = axum::Router::new()
                    .route("/dataset/ds/shacl", axum::routing::get(|| async { "ok" }))
                    .layer(axum::middleware::from_fn_with_state(
                        policy.clone(),
                        ip_rate_limit_middleware,
                    ));
                let resp = rt
                    .block_on(async { app.oneshot(req_with_ip("/dataset/ds/shacl")).await })
                    .unwrap();
                (
                    resp.status(),
                    resp.headers().get(header::RETRY_AFTER).cloned(),
                )
            });
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(
            retry_after.is_some(),
            "Retry-After 头在（429 形态回归）：{logs}"
        );
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("限流触发（429）"), "{logs}");
        assert!(logs.contains("layer=\"ip\""), "{logs}");
        assert!(logs.contains("key=ip:127.0.0.1"), "{logs}");
        assert!(logs.contains("retry_after_ms=2500"), "{logs}");
        // user 层（auth 之内——无认证 + ConnectInfo 兜底键 noauth:{addr}）
        let (status, logs) = crate::observability::test_capture::with_capture(|| {
            let app = axum::Router::new()
                .route("/dataset/ds/shacl", axum::routing::get(|| async { "ok" }))
                .layer(axum::middleware::from_fn_with_state(
                    policy,
                    user_rate_limit_middleware,
                ));
            let resp = rt
                .block_on(async { app.oneshot(req_with_ip("/dataset/ds/shacl")).await })
                .unwrap();
            resp.status()
        });
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(logs.contains("layer=\"user\""), "{logs}");
        assert!(logs.contains("key=noauth:127.0.0.1"), "{logs}");
    }

    /// 边界单测：VerifiedUser 在场时 user 层键 = u:{tenant}:{user}（批 AL 记
    /// 账口径回归——批 BI 未动该语义，此处随日志面顺手锁键形态）
    #[test]
    fn user_layer_key_with_identity() {
        let policy: Arc<dyn RateLimitPolicy> = Arc::new(DenyLimit);
        let rt = rt();
        let (_, logs) = crate::observability::test_capture::with_capture(|| {
            let app = axum::Router::new()
                .route("/dataset/ds/action", axum::routing::get(|| async { "ok" }))
                .layer(axum::middleware::from_fn_with_state(
                    policy,
                    user_rate_limit_middleware,
                ));
            let mut req = req_with_ip("/dataset/ds/action");
            req.extensions_mut().insert(VerifiedUser {
                tenant: "t1".into(),
                user: "bob".into(),
            });
            rt.block_on(async { app.oneshot(req).await }).unwrap();
        });
        assert!(logs.contains("key=u:t1:bob"), "{logs}");
    }
}
