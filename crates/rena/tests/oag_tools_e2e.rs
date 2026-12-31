//! 批 AP（ADR-AP2：OAG tools CLI 装配面）e2e 锁。
//!
//! INT-164：`--oag-tools-file` 全链（DataTool 发现 + 调用 + sparql-results
//! 输出）+ 未传参时 tools 面 404（缺省禁用零破坏）+ 装载 fail-fast
//! （full 审计档定义文件启动期非零退出——不静默降级，M-2 fail-fast 同族）。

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

/// 起 serve 子进程并轮询探活至就绪（actions_e2e.rs spawn_serve 同型）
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

/// 合法定义（DataTool 查询模板——INT-164 全链用；--load 播种同款标签谓语）
const GOOD_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/tool/SearchLabel>
    a oag:DataTool ;
    oag:name "search_label" ;
    oag:description "按标签检索节点" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $query }" ;
    oag:param [ oag:pname "query" ; oag:ptype xsd:string ; oag:required true ] ;
    oag:auditLevel oag:calls .
"#;

/// 非法定义（full 审计档——v3 预留注册期拒绝 → 启动 fail-fast）
const FULL_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/FullAudit>
    a oag:DataTool ;
    oag:name "full_audit" ;
    oag:sparql "SELECT ?s WHERE { ?s ?p ?o }" ;
    oag:auditLevel oag:full .
"#;

/// 播种数据文件（--load：两条标签）
const SEED: &str = "<https://ex.dev/ns/n1> <https://ex.dev/ns/label> \"北镇抚司\" .\n\
                    <https://ex.dev/ns/n2> <https://ex.dev/ns/label> \"锦衣卫\" .\n";

// 覆盖：测试设计批 AP 段 INT-164（--oag-tools-file CLI 装配全链：发现列表 +
// DataTool 调用全链〔参数绑定 → 安全替换 → sparql-results+json〕+ 审计写入 +
// 缺省未传 = tools 面 404；fail-fast = full 档文件启动期非零退出）
#[tokio::test]
async fn int164_oag_tools_file_assembly_and_fail_fast() {
    // —— 装配全链 ——
    let dir = tempfile::tempdir().unwrap();
    let tools_path = dir.path().join("tools.ttl");
    std::fs::write(&tools_path, GOOD_DOC).unwrap();
    let seed_path = dir.path().join("seed.ttl");
    std::fs::write(&seed_path, SEED).unwrap();
    let tools_s = tools_path.to_str().unwrap().to_string();
    let seed_s = seed_path.to_str().unwrap().to_string();
    let (_guard, port) = spawn_serve(&[
        "--oag-tools-file".to_string(),
        tools_s,
        "--load".to_string(),
        seed_s.clone(),
    ])
    .await;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    // 发现：单工具全字段
    let resp = client
        .get(format!("{base}/dataset/default/oag/tools"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "发现 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["tools"][0]["name"], "search_label", "工具在列：{body}");
    assert_eq!(body["tools"][0]["type"], "data", "类型：{body}");
    assert_eq!(body["tools"][0]["auditLevel"], "calls", "档位：{body}");
    // 调用全链：参数绑定 → 结果 JSON
    let resp = client
        .post(format!("{base}/dataset/default/oag/tools/search_label"))
        .header("Content-Type", "application/json")
        .body(r#"{"params": {"query": "北镇抚司"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "调用 200");
    assert!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .starts_with("application/sparql-results+json"),
        "sparql-results+json 出口"
    );
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["node"]["value"], "https://ex.dev/ns/n1",
        "命中播种数据：{json}"
    );
    // 审计 calls 档写入（独立小事务——urn:rena:oag:audit）
    let resp = client
        .post(format!("{base}/dataset/default/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(
            "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> { \
             ?c <https://rena.dev/oag#tool> \"search_label\" ; \
                <https://rena.dev/oag#callStatus> \"ok\" } }",
        )
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["n"]["value"], "1",
        "审计写入：{json}"
    );
    // 缺省未传（无 --oag-tools-file）= tools 面 404：以同端口下另一 serve
    //（仅 --load，无 tools）对照
    let (_guard2, port2) = spawn_serve(&["--load".to_string(), seed_s.clone()]).await;
    let resp = client
        .get(format!(
            "http://127.0.0.1:{port2}/dataset/default/oag/tools"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未装配 tools 面 404（零行为变化）");

    // —— fail-fast：full 审计档定义文件 → 启动期非零退出 ——
    ensure_no_proxy();
    let bad_path = dir.path().join("bad-tools.ttl");
    std::fs::write(&bad_path, FULL_DOC).unwrap();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port3 = free_port();
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &port3.to_string(),
            "--oag-tools-file",
            bad_path.to_str().unwrap(),
        ])
        .output()
        .expect("子进程执行");
    assert!(
        !out.status.success(),
        "full 档定义文件 → 启动期非零退出（fail-fast 防静默错档）"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--oag-tools-file"),
        "错误信息指认 --oag-tools-file：{stderr}"
    );
    assert!(stderr.contains("full"), "错误信息指认 full 档：{stderr}");
}
