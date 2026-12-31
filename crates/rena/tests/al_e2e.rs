//! 覆盖：测试设计批 AL 段 INT-1xx（CLI 装配面 e2e：2/3/4/5 段 auth-file +
//! 租户 ACL + --rate-limit 参数面，ADR-AL1/AL2 与 WP-P2-3a）。
//!
//! INT-149：--auth-file 三段 `tenant:user:hash` 与两段 `user:hash` 混装
//! 装配全链——alpha 租户 admin（rwa）写放行、default 租户 admin（r）读
//! 放行写拒（同名用户跨租户隔离经 CLI 真实二进制贯通）；非法六段行与
//! 四段未知主体行均在启动期 fail-fast；--rate-limit-burst 缺 --rate-limit clap 拒绝。

use std::process::{Child, Command, Stdio};
use std::sync::Once;

/// NO_PROXY 进程内置一次（isolation_e2e.rs 同例：Windows 系统代理劫持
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

/// 起 serve 子进程并轮询探活至就绪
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

// 覆盖：测试设计批 AL 段 INT-149（2/3/4/5 段 auth-file 装配 e2e：alpha:admin
// 三段行 + admin 两段行混装；acl-file 租户段规则——alpha:admin=default,rwa
// 与 admin=default,r 同名跨租户隔离；六段非法段数与四段未知主体 fail-fast；
// --rate-limit-burst 缺 --rate-limit clap 退出码 2）
#[tokio::test]
async fn int149_tenant_auth_file_assembly_e2e() {
    let dir = tempfile::tempdir().unwrap();
    // auth-file：三段（alpha:admin）+ 两段（admin → default 租户）混装
    let auth_path = dir.path().join("auth.htpasswd");
    std::fs::write(
        &auth_path,
        format!(
            "# 批 AL 测试夹具（弱参数 argon2id）\nalpha:admin:{}\nadmin:{}\n",
            weak_phc("alpha-pw", b"alpha-salt-16by"),
            weak_phc("default-pw", b"default-salt1")
        ),
    )
    .unwrap();
    // acl-file：租户段规则（alpha 租户 rwa / default 租户 r——同名 admin
    // 跨租户隔离）
    let acl_path = dir.path().join("acl.rules");
    std::fs::write(
        &acl_path,
        "# 批 AL 规则\nalpha:admin=default,rwa\nadmin=default,r\n",
    )
    .unwrap();
    let auth_s = auth_path.to_str().unwrap().to_string();
    let acl_s = acl_path.to_str().unwrap().to_string();
    let (_guard, port) = spawn_serve(&[
        "--auth-file".to_string(),
        auth_s.clone(),
        "--acl-file".to_string(),
        acl_s.clone(),
    ])
    .await;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    // alpha:admin（三段行）→ rwa：GSP 写放行
    let resp = client
        .post(format!("{base}/dataset/default/data?default"))
        .basic_auth("admin", Some("alpha-pw"))
        .header("Content-Type", "text/turtle")
        .body("<urn:a:1> <urn:b:1> <urn:c:1> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "alpha:admin 写放行（rwa）");
    // default:admin（两段行）→ r：读放行 / 写拒（同名跨租户隔离）
    let resp = client
        .get(format!(
            "{base}/dataset/default/query?query=ASK%20%7B%20?s%20?p%20?o%20%7D"
        ))
        .basic_auth("admin", Some("default-pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "default:admin 读放行（r）");
    let resp = client
        .post(format!("{base}/dataset/default/data?default"))
        .basic_auth("admin", Some("default-pw"))
        .header("Content-Type", "text/turtle")
        .body("<urn:x:1> <urn:x:2> <urn:x:3> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "default:admin 写拒（r 档——租户隔离）");
    // 错密码 401（alpha 密码对 default 条目不成立——两租户都不匹配）
    let resp = client
        .get(format!(
            "{base}/dataset/default/query?query=ASK%20%7B%20?s%20?p%20?o%20%7D"
        ))
        .basic_auth("admin", Some("wrong"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "错密码 401");
    // 六段畸形行 fail-fast：启动期报错退出（PHC 无冒号 → 仅允许 2/3/4/5 段）
    let bad_segs_path = dir.path().join("auth-bad-segs.htpasswd");
    std::fs::write(&bad_segs_path, "a:b:c:d:e:f\n").unwrap();
    let bin = env!("CARGO_BIN_EXE_rena");
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &free_port().to_string(),
            "--auth-file",
            bad_segs_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "六段行须启动期失败");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--auth-file") && stderr.contains("TENANT:USER:HASH"),
        "错误信息指认合法段数形态：{stderr}"
    );
    // 四段行含未知主体类别时亦须启动期 fail-fast
    let bad_principal_path = dir.path().join("auth-bad-principal.htpasswd");
    std::fs::write(&bad_principal_path, "a:b:c:d\n").unwrap();
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &free_port().to_string(),
            "--auth-file",
            bad_principal_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "四段未知主体行须启动期失败");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--auth-file") && stderr.contains("未知主体类别"),
        "错误信息指认未知主体类别：{stderr}"
    );
    // --rate-limit-burst 缺 --rate-limit：clap requires 拒绝（退出码 2）
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &free_port().to_string(),
            "--rate-limit-burst",
            "10",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "--rate-limit-burst 缺 --rate-limit 须 clap 拒绝"
    );
}
