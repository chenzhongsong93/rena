//! 批 AQ（ADR-AQ3）CLI 装配锁：CLI 无 score 配置参数（裁决：v2 mock 无
//! 配置面，注册表注入仅编程面/测试装配，HTTP 管理端点归下批 HTTP provider
//! 批）——serve 常规装配（无挂载）下 rena:score 查询必须 fail-closed 报错
//! （400），**绝不静默空结果**；常规查询零退化。
//!
//! 经 `env!("CARGO_BIN_EXE_rena")` 起真实二进制（e2e.rs 同型：临时端口
//! bind :0 取号——批 AF Windows OS 保留段踩坑口径；NO_PROXY 进程内置一次）。

use std::process::{Child, Command, Stdio};
use std::sync::Once;

fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("probe bind");
    probe.local_addr().expect("local_addr").port()
}

struct KillGuard(Child);

impl Drop for KillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// 覆盖:测试设计批 AQ 段（CLI 装配：无参数 = 无注入 = fail-closed 报错）
#[tokio::test]
async fn aq_cli_no_score_params_fail_closed() {
    ensure_no_proxy();
    let dir = tempfile::tempdir().unwrap();
    let ttl = dir.path().join("aq.ttl");
    std::fs::write(
        &ttl,
        "@prefix : <urn:aq/> .\n:n1 :kind :k1 .\n:n2 :kind :k2 .\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let port_s = port.to_string();
    let child = Command::new(bin)
        .args(["serve", "--load", ttl.to_str().unwrap(), "--port", &port_s])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = KillGuard(child);
    let base = format!("http://127.0.0.1:{port}");

    // 轮询健康端点等服务起来（e2e.rs 同型）
    let client = reqwest::Client::new();
    let mut ok = false;
    for _ in 0..50 {
        if client.get(format!("{base}/$/health")).send().await.is_ok() {
            ok = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(ok, "server did not start");

    // rena:score 查询：无注入 → 400 fail-closed 报错（不静默空结果）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(
            "PREFIX fn: <https://rena.dev/fn#> \
             SELECT ?node ?rena_score WHERE { ?node fn:score \"mock@1\" }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "无注入 = ScorerNotFound 400");
    let body = resp.text().await.unwrap();
    assert!(body.contains("scorer"), "报错可见：{body}");

    // 对照：常规查询零退化（CLI 装配行为不变）
    let resp2 = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("PREFIX : <urn:aq/> SELECT ?s WHERE { ?s :kind ?k }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200, "常规查询零退化");
    let json: serde_json::Value = resp2.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().map(Vec::len),
        Some(2),
        "常规查询结果完整"
    );
}
