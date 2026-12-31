//! 批 AI（rena-server 三级隔离续批：CLI 装配面 + TLS，ADR-AI1~AI3）e2e 锁。
//!
//! INT-135：--auth-file（argon2id 哈希凭证）+ --acl-file（per-dataset ACL）
//! 全链装配——对凭证 200 / 错密码 401 / ACL r 档读放行写拒 / 误配
//! fail-fast（--acl-file 缺认证面 = 启动期报错）。
//! INT-140：--tls-cert/--tls-key HTTPS e2e——自签证书（rcgen 运行时生成，
//! 测试自签夹具，私钥不入仓规避 gitleaks 面）经 https 探活 200、
//! Basic 认证在 TLS 通道上生效、明文 http 打 TLS 端口被拒；
//! 参数单只给（cert 无 key）clap 拒绝。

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

/// 临时端口取号（tests/e2e.rs free_port 同型：bind :0 取号后释放探针）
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

/// 弱参数 PHC 夹具（m=64 KiB/t=1/p=1 固定盐——确定性，测试面加速；
/// 参数藏在 PHC 串内即校验参数，ADR-AI1）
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

/// 起 serve 子进程并轮询探活至就绪（scheme = http/https 决定探活客户端）
async fn spawn_serve(args: &[String], tls: bool) -> (KillGuard, u16) {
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
    let client = if tls {
        reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap()
    } else {
        reqwest::Client::new()
    };
    let scheme = if tls { "https" } else { "http" };
    for _ in 0..100 {
        if client
            .get(format!("{scheme}://127.0.0.1:{port}/$/health"))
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

// 覆盖：测试设计批 AI 段 INT-135（--auth-file + --acl-file CLI 装配全链：
// 哈希对凭证放行 / 错密码 401 / ACL r 档读放行写拒 / 误配 fail-fast）
#[tokio::test]
async fn int135_auth_file_and_acl_file_assembly() {
    let dir = tempfile::tempdir().unwrap();
    // auth-file：admin（rwa on default）+ reader（r on default）弱参数哈希
    let auth_path = dir.path().join("auth.htpasswd");
    std::fs::write(
        &auth_path,
        format!(
            "# 测试夹具（弱参数 argon2id）\nadmin:{}\nreader:{}\n",
            weak_phc("s3cret", b"admin-salt-16byt"),
            weak_phc("r1", b"reader-salt-16by")
        ),
    )
    .unwrap();
    let acl_path = dir.path().join("acl.rules");
    std::fs::write(
        &acl_path,
        "# 测试规则\nadmin=default,rwa\nreader=default,r\n",
    )
    .unwrap();
    let auth_s = auth_path.to_str().unwrap().to_string();
    let acl_s = acl_path.to_str().unwrap().to_string();
    let (_guard, port) = spawn_serve(
        &[
            "--auth-file".to_string(),
            auth_s.clone(),
            "--acl-file".to_string(),
            acl_s.clone(),
        ],
        false,
    )
    .await;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    // 哈希对凭证放行（admin 写 + reader 读）
    let resp = client
        .post(format!("{base}/dataset/default/data?default"))
        .basic_auth("admin", Some("s3cret"))
        .header("Content-Type", "text/turtle")
        .body("<urn:a:1> <urn:b:1> <urn:c:1> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "admin 哈希对凭证写放行（rwa）");
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .basic_auth("reader", Some("r1"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "reader 哈希对凭证读放行（r）");
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["c"]["value"]
            .as_str()
            .unwrap(),
        "1"
    );
    // 错密码 401 / 无凭证 401（哈希面 HTTP 形态）
    for (u, p) in [("admin", "wrong"), ("reader", "wrong")] {
        let resp = client
            .post(format!("{base}/dataset/default/query"))
            .basic_auth(u, Some(p))
            .header("Content-Type", "application/sparql-query")
            .body("ASK { ?s ?p ?o }")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "错密码 401（{u}）");
    }
    // ACL：reader（r 档）写拒 403
    let resp = client
        .post(format!("{base}/dataset/default/data?default"))
        .basic_auth("reader", Some("r1"))
        .header("Content-Type", "text/turtle")
        .body("<urn:x:1> <urn:x:2> <urn:x:3> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "reader 写拒（ACL r 档）");
    // 误配 fail-fast：--acl-file 无认证面 → 启动期报错退出（非 0 + 错误信息）
    let bin = env!("CARGO_BIN_EXE_rena");
    let port2 = free_port();
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &port2.to_string(),
            "--acl-file",
            acl_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "--acl-file 缺认证面须启动期失败");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--acl-file"),
        "错误信息指认 --acl-file 误配：{stderr}"
    );
}

// 覆盖：测试设计批 AI 段 INT-140（TLS e2e：--tls-cert/--tls-key HTTPS 监听——
// 自签夹具 https 探活 200 / Basic 认证在 TLS 通道生效 / 明文 http 被拒 /
// 单只给 cert clap 拒绝）
#[tokio::test]
async fn int140_tls_https_e2e() {
    // 测试自签夹具：rcgen 运行时生成（私钥不入仓——规避 gitleaks 告警面，
    // ADR-AI3 取舍注记）；SAN 127.0.0.1 + 客户端 danger_accept_invalid_certs
    use rcgen::{CertificateParams, KeyPair};
    let key_pair = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    let cert = params.self_signed(&key_pair).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cert_path = dir.path().join("test-selfsigned-cert.pem");
    let key_path = dir.path().join("test-selfsigned-key.pem");
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, key_pair.serialize_pem()).unwrap();
    let (_guard, port) = spawn_serve(
        &[
            "--auth".to_string(),
            "admin:s3cret".to_string(),
            "--tls-cert".to_string(),
            cert_path.to_str().unwrap().to_string(),
            "--tls-key".to_string(),
            key_path.to_str().unwrap().to_string(),
        ],
        true,
    )
    .await;
    let https = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();
    let base = format!("https://127.0.0.1:{port}");
    // ① 探活豁免（TLS 通道上无凭证 200——证明握手 + HTTP 服务均成立）
    let resp = https.get(format!("{base}/$/health")).send().await.unwrap();
    assert_eq!(resp.status(), 200, "https 探活 200");
    // ② Basic 认证在 TLS 通道上生效：对凭证 200 / 无凭证 401
    let resp = https
        .post(format!("{base}/dataset/default/query"))
        .basic_auth("admin", Some("s3cret"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "TLS 通道对凭证查询 200");
    let resp = https
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "TLS 通道无凭证 401");
    // ③ 明文 http 打 TLS 端口：握手失败（连接层错，非 HTTP 状态码）
    let plain = reqwest::Client::new();
    let resp = plain
        .get(format!("http://127.0.0.1:{port}/$/health"))
        .send()
        .await;
    assert!(
        resp.is_err(),
        "明文 http 打 TLS 端口须握手失败（收到 {resp:?}）"
    );
    // ④ 参数成对性：单只给 --tls-cert → clap 解析期拒绝（退出码 2）
    let bin = env!("CARGO_BIN_EXE_rena");
    let port2 = free_port();
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &port2.to_string(),
            "--tls-cert",
            cert_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "单只给 --tls-cert 须 clap 拒绝（退出码 2）"
    );
}
