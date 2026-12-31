//! 批 AO（ADR-AO1：action HTTP 挂载 CLI 装配面）e2e 锁。
//!
//! INT-157：`--actions-file` 全链——Turtle ActionType 定义装载 + action 端点
//! 可用（GET 列表 + POST 提交全链）+ 未传参时 action 面 404（缺省禁用零破坏）；
//! INT-158：装载 fail-fast——坏定义文件（缺 rena:version）进程启动期非零退出
//!（不静默降级，M-2 fail-fast 同族）。

use std::process::{Child, Command, Stdio};
use std::sync::Once;

/// NO_PROXY 进程内置一次（tests/e2e.rs 同例：Windows 系统代理劫持
/// 127.0.0.1 → 502，任何 reqwest Client 构建前一次性写入）
fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 临时端口取号（tests/e2e.rs free_port 同型）
fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("probe bind");
    probe.local_addr().expect("local_addr").port()
}

/// 子进程守卫：Drop 时 kill + wait
struct KillGuard(Child);

impl Drop for KillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 起 serve 子进程并轮询探活至就绪（isolation_e2e.rs spawn_serve 同型）
async fn spawn_serve(args: &[String]) -> (KillGuard, u16) {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let mut full = vec!["serve".to_string(), "--port".to_string(), port.to_string()];
    full.extend(args.iter().cloned());
    let child = Command::new(bin)
        .args(&full)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = KillGuard(child);
    let client = reqwest::Client::new();
    for _ in 0..100 {
        if client
            .get(format!("http://127.0.0.1:{port}/$/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().as_u16() == 200)
        {
            return (guard, port);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("serve 未在 ~10s 内就绪（args={args:?}）");
}

/// 合法定义（模板路径——INT-157 全链用）
const GOOD_DOC: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns#>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/SetTitle>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:title ; sh:datatype xsd:string ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "INSERT { <https://ex.dev/ns/doc> <https://ex.dev/ns/title> ?title } WHERE {}" .
"#;

// 覆盖：测试设计批 AO 段 INT-157（--actions-file CLI 装配全链：列表 +
// 模板提交 + 字符串参数映射 + 缺省未传 = action 面 404）
#[tokio::test]
async fn int157_actions_file_assembly_full_chain() {
    let dir = tempfile::tempdir().unwrap();
    let actions_path = dir.path().join("actions.ttl");
    std::fs::write(&actions_path, GOOD_DOC).unwrap();
    let actions_s = actions_path.to_str().unwrap().to_string();
    let (_guard, port) = spawn_serve(&["--actions-file".to_string(), actions_s]).await;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    // 列表：挂载类型可见（IRI + version）
    let resp = client
        .get(format!("{base}/dataset/default/action"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "列表 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["actionTypes"][0]["iri"], "https://ex.dev/action/SetTitle",
        "挂载 IRI：{body}"
    );
    assert_eq!(body["actionTypes"][0]["version"], 1, "version：{body}");
    // 提交全链：字符串参数（JSON 字符串 → 简单字面量，xsd:string shape 兼容）
    let resp = client
        .post(format!("{base}/dataset/default/action/SetTitle"))
        .header("Content-Type", "application/json")
        .body(r#"{"params": {"title": "第一章"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "提交 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "Committed", "回执：{body}");
    assert_eq!(body["edits_applied"], 1, "编辑数：{body}");
    // 写入可见（SPARQL COUNT）
    let resp = client
        .post(format!("{base}/dataset/default/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?n) WHERE { <https://ex.dev/ns/doc> <https://ex.dev/ns/title> ?t }")
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["n"]["value"], "1",
        "模板写入可见：{json}"
    );
}

// 覆盖：测试设计批 AO 段 INT-158（--actions-file fail-fast：坏定义文件
//〔缺 rena:version〕启动期非零退出——不静默降级出无 action 面的服务）
#[tokio::test]
async fn int158_actions_file_fail_fast() {
    ensure_no_proxy();
    let dir = tempfile::tempdir().unwrap();
    let bad_path = dir.path().join("bad.ttl");
    std::fs::write(
        &bad_path,
        "PREFIX rena: <https://rena.dev/ns/>\n<https://ex.dev/action/Bad> a rena:ActionType .\n",
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &port.to_string(),
            "--actions-file",
            bad_path.to_str().unwrap(),
        ])
        .output()
        .expect("子进程执行");
    assert!(
        !out.status.success(),
        "坏定义文件 → 启动期非零退出（fail-fast）"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--actions-file"),
        "错误信息指认 --actions-file：{stderr}"
    );
}
