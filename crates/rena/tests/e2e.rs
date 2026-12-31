//! 端到端冒烟（路线图 P0 验收第 3 条 / 测试设计 §4.1 E2E-001）：
//! Turtle 加载 → HTTP 服务 → SPARQL SELECT → sparql-results+json。
//!
//! 经 `env!("CARGO_BIN_EXE_rena")` 定位真实二进制起子进程（**临时端口**
//! bind :0 取号——批 AF 环境踩坑：旧固定端口 13030 在本机落 Windows OS 级
//! 保留段，spawn 即 AddrInUse 10048 而 netstat 无监听、netsh excludedportrange
//! 非管理员不可见；serve_disk_recovery.rs free_port 同型先例），轮询
//! `/$/health` 待启动，POST 查询断言 JSON 含预期字面量；KillGuard 保证子进程不泄漏。

use std::process::{Child, Command, Stdio};
use std::sync::Once;

/// NO_PROXY 进程内置一次（serve_disk_recovery.rs 同例，口径与安全论证见其文件头）：
/// Windows 系统代理（ProxyEnable=1）下 reqwest 0.12 默认读注册表代理，127.0.0.1
/// 自起服务请求会被劫持返 502（批 R T5 零退化轮实测捕获）；任何 reqwest Client
/// 构建前一次性写入，edition=2021 下 set_var 为安全 fn
fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 临时端口取号（serve_disk_recovery.rs free_port 同型：bind :0 读端口号后
/// 释放探针——固定端口会周期性撞 OS 保留段/占用，见模块注释批 AF 踩坑）
fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("probe bind");
    probe.local_addr().expect("local_addr").port()
}

/// 子进程守卫：Drop 时 kill + wait，断言失败/panic 路径也不泄漏进程
struct KillGuard(Child);

impl Drop for KillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// 覆盖:路线图 P0 验收 3 / 测试设计§4.1 E2E-001
#[tokio::test]
async fn e2e_smoke() {
    ensure_no_proxy();
    let dir = tempfile::tempdir().unwrap();
    let ttl = dir.path().join("novel.ttl");
    std::fs::write(
        &ttl,
        "@prefix : <http://ex.org/> .\n:peiche a :Character ; :name \"裴澈\" .\n",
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

    // 轮询健康端点等服务起来（最长 ~5s）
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

    // POST SPARQL SELECT（具体谓语 :name，不用变量谓语——执行器 Unsupported）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(
            "PREFIX : <http://ex.org/>\nSELECT ?s ?name WHERE { ?s a :Character . ?s :name ?name }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["head"]["vars"], serde_json::json!(["s", "name"]));
    assert_eq!(json["results"]["bindings"][0]["name"]["value"], "裴澈");
    assert_eq!(
        json["results"]["bindings"][0]["s"]["value"],
        "http://ex.org/peiche"
    );
}
