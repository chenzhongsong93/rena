//! 共享 HTTP 集成测试 helper（进程内服务启动 + `NO_PROXY` 守卫）。
//!
//! 运行前置（Windows 系统代理环境）：`spawn` 会在进程内首次调用时设置
//! `NO_PROXY=127.0.0.1,localhost`，防止 `reqwest` 将回环测试请求劫持至系统代理。
//!
//! 落位说明：`tests/` 下子目录不编译为独立测试目标，各测试文件经 `mod common;` 共用。
#![allow(dead_code)]

/// 起进程内 HTTP 服务（bind 127.0.0.1:0 + tokio::spawn）
pub async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// 进程内一次性设置 `NO_PROXY`，确保回环请求直连。
fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}
