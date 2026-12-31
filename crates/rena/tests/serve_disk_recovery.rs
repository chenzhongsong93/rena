//! 批 I T5：DiskDataset 崩溃恢复 HTTP 全链路 E2E（E2E-021，真恢复断言非 mock）。
//!
//! 覆盖:测试设计§4.3 E2E-021（kill→重启→WAL 恢复；与 STO-051~058 单元级互证——
//! STO 用例在 crates/rena-storage/tests/wal_recovery.rs 以进程内 DiskDataset 直驱
//! 加 drop 模拟崩溃；本文件起真实 rena 子进程、Child::kill() 强制终止
//! （Unix SIGKILL / Windows TerminateProcess 等效 kill -9，无优雅关闭无
//! checkpoint），经 HTTP update/query 全链路断言「已提交不丢、未提交不生效」）。
//! 分层覆盖披露：E2E 层 kill -9 实测 wal 尾部恒落记录边界（两次真实 kill
//! trailing_bytes=0），torn write 恢复由单元层 flip_byte 注入确定性覆盖
//! （wal_recovery.rs torn_write_truncated_at_crc / wal_crc_mismatch_mid_file_truncates）
//! ——分层覆盖，非 E2E 面缺口。
//!
//! 持久性依据（实读 crates/rena-storage/src/disk.rs commit 序 + src/wal/{mod,recovery}.rs）：
//! commit = wal.append(DictEntry*) → wal.append(InsertBatch) → wal.append(Commit)
//! → wal.sync()（fsync）→ 内存索引生效。故 HTTP 204 ack ⇒ WAL 已 fsync ⇒ kill -9
//! 后必可回放恢复；回放遇 Commit 才推已提交流，无 Commit 尾部事务整体丢弃
//! （未提交不生效/全或无，禁部分可见）。
//!
//! 边界披露：kill -9 类测试只能证「204 ⇒ 已 write(2)」，证不了「⇒ 已 fsync」
//! （变异删 wal.sync() 存活，kill 不丢 OS 页缓存；断电持久性需 OS 级故障注入，
//! 超出本层）。ack⇒fsync 读码链：disk.rs commit wal.append(Commit)→wal.sync()
//! 先于 commit_apply，update_http.rs 204 在 execute_update 返 Ok 后。T7 债务登记候选。
//!
//! NO_PROXY 口径（计划 Task5 Step2.1：测试内 std::env::set_var 前置）：Windows 系统
//! 代理环境下 reqwest 默认走系统代理，127.0.0.1 自起服务请求会被劫持返 502；仓内
//! 惯用法（评审 B M-4）为命令行 `NO_PROXY=127.0.0.1,localhost cargo test …` 前缀，
//! 本测试 in-code set_var 双保险（环境缺席时仍可跑）。safety 说明：工作区
//! edition=2021，`std::env::set_var` 为安全 fn（edition 2024 起方降级 unsafe——
//! 若未来升 edition 须先审本调用点）；经 `std::sync::Once` 保证全部用例在任何
//! reqwest Client 构建前一次性写入，写入值恒定，无并发改 env 竞争。
//!
//! TDD 红/绿证据（评审 M-8 硬性要求；命令：
//! `NO_PROXY=127.0.0.1,localhost cargo test -p rena --test serve_disk_recovery`）：
//!   首跑即 PASS 属正常（WAL/恢复链路批 A 已落地，T5 是纯测试 Task）——红步骤按计划
//!   Step1 以「探针反证」替代：临时把 disk_serve_kill_mid_write_committed_survives
//!   重启后总量断言改 `assert_eq!(total, 0)`（COUNT==0）确认 FAIL 后恢复。
//!   红（2026-08-11，反证 FAIL 输出，逐字）：
//!     running 1 test
//!     E2E-021 in-flight 批次 5 ack(204)=true
//!     E2E-021 in-flight 批次 6 ack(204)=false
//!     E2E-021 in-flight 批次 7 ack(204)=false
//!     thread 'disk_serve_kill_mid_write_committed_survives' (59336) panicked at
//!     crates\rena\tests\serve_disk_recovery.rs:279:5:
//!     assertion `left == right` failed: 反证探针：COUNT==0 应 FAIL
//!       left: 60
//!      right: 0
//!     test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 2 filtered out
//!   绿（2026-08-11，恢复断言后全量 PASS 输出，逐字）：
//!     running 3 tests
//!     E2E-021 in-flight 批次 5 ack(204)=true
//!     E2E-021 in-flight 批次 6 ack(204)=false
//!     E2E-021 in-flight 批次 7 ack(204)=false
//!     E2E-021 无幻影：kill 前 40 == 重启后 40
//!     E2E-021 kill→重启：已 ack 存活 6 批 + 未 ack 整批落盘 0 批，总量 60
//!     E2E-021 恢复可写：二次崩溃后总量仍 30
//!     test disk_serve_restart_no_spurious_data ... ok
//!     test disk_serve_kill_mid_write_committed_survives ... ok
//!     test disk_serve_reopen_continues_accepting_writes ... ok
//!     test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
//!   评审修复（2026-08-11，M1/M3）：内容断言升级 (s,o) 有序对精确相等 + in-flight
//!   分布单面软告警；三连跑全绿（分布 2/1、1/2、1/2，软告警本轮均未触发）。

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Once;
use std::time::Duration;

/// 写循环规模：顺序已 ack 基线批次数 / 并发 in-flight 批次数 / 每批三元组数
const BASELINE_BATCHES: u32 = 5;
const INFLIGHT_BATCHES: u32 = 3;
const PER_BATCH: u32 = 10;

/// NO_PROXY 进程内置一次（口径与安全论证见文件头注释）
fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 空闲端口探测：bind 127.0.0.1:0 取系统分配端口后释放（常规做法；释放到 serve
/// 再绑之间存在理论竞态窗口——冲突时 serve 起不来，wait_ready 超时报错而非假绿）
fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("probe bind");
    probe.local_addr().expect("local_addr").port()
}

/// 子进程守卫：Drop 时 kill + wait，断言失败/panic 路径也不泄漏进程（e2e.rs 同型）。
/// kill 的 PID 必来自本测试 Command::spawn 返回的 Child（纪律：严禁误杀系统进程）
struct KillGuard(Option<Child>);

impl KillGuard {
    /// spawn `rena serve --storage disk --dir <dir> --port <port>`
    fn spawn(dir: &Path, port: u16) -> Self {
        let port_s = port.to_string();
        let dir_s = dir.to_str().expect("dir utf8").to_string();
        let child = Command::new(env!("CARGO_BIN_EXE_rena"))
            .args([
                "serve",
                "--storage",
                "disk",
                "--dir",
                &dir_s,
                "--port",
                &port_s,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rena serve --storage disk");
        Self(Some(child))
    }

    /// 强制终止（kill -9 等效：无优雅关闭、无 checkpoint——崩溃语义）并 reap；
    /// 调用后守卫置空（Drop 不再二次 kill）
    fn crash(mut self) {
        let mut child = self.0.take().expect("child present");
        child.kill().expect("kill child");
        child.wait().expect("wait child");
    }
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn http_client() -> reqwest::Client {
    ensure_no_proxy();
    reqwest::Client::new()
}

/// 轮询 /$/health 待服务就绪（WAL 回放在启动路径内，最长 ~10s）
async fn wait_ready(client: &reqwest::Client, port: u16) {
    let url = format!("http://127.0.0.1:{port}/$/health");
    for _ in 0..100 {
        if client.get(&url).send().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("server did not start on port {port}");
}

/// 单批 INSERT DATA：每批 PER_BATCH 条，批号编入 IRI（谓语 p{batch}、主语
/// b{batch}/s{j}、宾语 o{batch}/{j}）——重启后逐批期望值由此精确重算（内容断言）
fn batch_update_body(batch: u32) -> String {
    let mut body = String::from("INSERT DATA { ");
    for j in 0..PER_BATCH {
        body.push_str(&format!(
            "<http://e/b{batch}/s{j}> <http://e/p{batch}> <http://e/o{batch}/{j}> . "
        ));
    }
    body.push('}');
    body
}

/// POST /dataset/default/update 单批，返回 HTTP 状态码；连接错误（kill 窗口
/// 内连接被重置/拒绝）向上传 Err——调用方据此判定该批 ack 与否
async fn post_update(client: &reqwest::Client, port: u16, batch: u32) -> reqwest::Result<u16> {
    let resp = client
        .post(format!("http://127.0.0.1:{port}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body(batch_update_body(batch))
        .send()
        .await?;
    Ok(resp.status().as_u16())
}

/// POST application/sparql-query，取 results.bindings 数组（非 200 即 panic——
/// 恢复后实例须可正常服务，查询失败不是预期分支）
async fn select_bindings(
    client: &reqwest::Client,
    port: u16,
    sparql: &str,
) -> Vec<serde_json::Value> {
    let resp = client
        .post(format!("http://127.0.0.1:{port}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(sparql.to_string())
        .send()
        .await
        .expect("query send");
    assert_eq!(resp.status(), 200, "query 应 200");
    let json: serde_json::Value = resp.json().await.expect("results json");
    json["results"]["bindings"]
        .as_array()
        .expect("bindings array")
        .clone()
}

/// 批次 b 的实际 (s,o) 有序对集合：`SELECT ?s ?o WHERE { ?s <p{b}> ?o }`
/// （评审 M3：主语集升级为 (s,o) 对——宾语错配/串批也能被内容断言捕获）
async fn batch_pairs(
    client: &reqwest::Client,
    port: u16,
    batch: u32,
) -> BTreeSet<(String, String)> {
    let rows = select_bindings(
        client,
        port,
        &format!("SELECT ?s ?o WHERE {{ ?s <http://e/p{batch}> ?o }}"),
    )
    .await;
    rows.iter()
        .map(|r| {
            (
                r["s"]["value"].as_str().expect("s value").to_string(),
                r["o"]["value"].as_str().expect("o value").to_string(),
            )
        })
        .collect()
}

/// 批次 b 的期望 (s,o) 有序对集合（与 batch_update_body 的 IRI 编排一一对应）
fn expected_pairs(batch: u32) -> BTreeSet<(String, String)> {
    (0..PER_BATCH)
        .map(|j| {
            (
                format!("http://e/b{batch}/s{j}"),
                format!("http://e/o{batch}/{j}"),
            )
        })
        .collect()
}

/// 默认图三元组总数（变量谓语裸 BGP，union_default_http.rs 同形态）
async fn count_all(client: &reqwest::Client, port: u16) -> usize {
    select_bindings(client, port, "SELECT ?s ?p ?o WHERE { ?s ?p ?o }")
        .await
        .len()
}

// 覆盖:测试设计§4.3 E2E-021 场景A+B 复合（写循环中 kill：已 ack 批次全量存活；
// in-flight 未 ack 批次全或无——未提交不生效/禁部分可见）
#[tokio::test]
async fn disk_serve_kill_mid_write_committed_survives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let port = free_port();
    let client = http_client();

    // ① spawn rena serve --storage disk --dir <tmp>（子进程，端口随机）
    let server = KillGuard::spawn(dir.path(), port);
    wait_ready(&client, port).await;

    // ② 顺序写基线批次：逐批等 ack——204 ⇒ commit+fsync 已完成（disk.rs commit 序：
    //    DictEntry* → InsertBatch → Commit → wal.sync() → 内存索引生效）
    for b in 0..BASELINE_BATCHES {
        let code = post_update(&client, port, b)
            .await
            .expect("baseline update");
        assert_eq!(code, 204, "基线批次 {b} 应 ack 204");
    }

    // ③ 并发打 in-flight 批次后立即 kill（写中崩溃窗口）；ack(204) 与否逐批记录
    let mut handles = Vec::new();
    for b in BASELINE_BATCHES..BASELINE_BATCHES + INFLIGHT_BATCHES {
        let c = client.clone();
        handles.push((
            b,
            tokio::spawn(async move { post_update(&c, port, b).await }),
        ));
    }
    // 让请求真正进入 server 写路径后强制终止（10ms 窗口：已 fsync 的批次 ack，
    // 未完成的批次连接被重置——两种结果都在断言口径内）
    tokio::time::sleep(Duration::from_millis(10)).await;
    server.crash();
    let mut inflight_acked: Vec<u32> = Vec::new();
    for (b, h) in handles {
        // timeout(5s) 兜底：连接重置通知极端情况下迟滞也不挂死测试
        let acked = matches!(
            tokio::time::timeout(Duration::from_secs(5), h).await,
            Ok(Ok(Ok(204)))
        );
        println!("E2E-021 in-flight 批次 {b} ack(204)={acked}");
        if acked {
            inflight_acked.push(b);
        }
    }
    // 评审 M1 软告警：in-flight ack 分布单面（全 ack 或全未 ack）时场景 B 另一面
    // 本轮未命中——不 panic（单面分布仍是合法结果，单元层 wal_recovery 兜底覆盖）
    let unacked_n = INFLIGHT_BATCHES as usize - inflight_acked.len();
    if inflight_acked.is_empty() || unacked_n == 0 {
        println!(
            "软告警：in-flight ack 分布单面（acked={}/unacked={unacked_n}），场景 B 面本轮未命中（单元层 wal_recovery 兜底）",
            inflight_acked.len()
        );
    }

    // ④ 同 --dir 重启（open = checkpoint 页状态 + WAL 已提交流回放）
    let server2 = KillGuard::spawn(dir.path(), port);
    wait_ready(&client, port).await;

    // ⑤ 断言 A（已提交不丢）：基线 + 已 ack 的 in-flight 批次，逐批 COUNT==10
    //    且 (s,o) 有序对集合精确相等（计数+内容双重断言）
    let mut must_survive: Vec<u32> = (0..BASELINE_BATCHES).collect();
    must_survive.extend_from_slice(&inflight_acked);
    for b in &must_survive {
        let got = batch_pairs(&client, port, *b).await;
        assert_eq!(
            got,
            expected_pairs(*b),
            "已 ack 批次 {b} 须 10 条 (s,o) 对全量存活（已提交不丢）"
        );
    }

    // ⑤ 断言 B（未提交不生效/全或无）：未 ack 的 in-flight 批次要么 0 条要么
    //    整批 10 条（kill 前已 commit+fsync 落 WAL）——禁部分可见
    let mut unacked_landed = 0usize;
    for b in BASELINE_BATCHES..BASELINE_BATCHES + INFLIGHT_BATCHES {
        if inflight_acked.contains(&b) {
            continue;
        }
        let got = batch_pairs(&client, port, b).await;
        assert!(
            got.is_empty() || got == expected_pairs(b),
            "未 ack 批次 {b} 禁部分可见（实际 {} 条：未提交不生效/全或无）",
            got.len()
        );
        if !got.is_empty() {
            unacked_landed += 1;
        }
    }

    // ⑤ 总量钉扎：COUNT(*) == 已 ack×10 + 整批落盘的未 ack 批×10——
    //    无 WAL 重放幻影三元组、无半批残留
    let expect_total = (must_survive.len() + unacked_landed) * PER_BATCH as usize;
    let total = count_all(&client, port).await;
    assert_eq!(
        total, expect_total,
        "重启后总量 == 存活整批×10（无幻影/无半批）"
    );
    println!(
        "E2E-021 kill→重启：已 ack 存活 {} 批 + 未 ack 整批落盘 {unacked_landed} 批，总量 {total}",
        must_survive.len()
    );
    server2.crash();
}

// 覆盖:测试设计§4.3 E2E-021 场景B 确定性面（全部 ack 后 kill：重启 COUNT(*) ==
// kill 前水位，零幻影三元组——不多不少）
#[tokio::test]
async fn disk_serve_restart_no_spurious_data() {
    let dir = tempfile::tempdir().expect("tempdir");
    let port = free_port();
    let client = http_client();

    let server = KillGuard::spawn(dir.path(), port);
    wait_ready(&client, port).await;
    for b in 0..4 {
        let code = post_update(&client, port, b).await.expect("update send");
        assert_eq!(code, 204, "批次 {b} 应 ack 204");
    }
    let before = count_all(&client, port).await;
    assert_eq!(before, 40, "kill 前水位 = 4 批×10");
    server.crash();

    let server2 = KillGuard::spawn(dir.path(), port);
    wait_ready(&client, port).await;
    let after = count_all(&client, port).await;
    assert_eq!(
        after, before,
        "重启后 COUNT(*) 回到 kill 前水位（无 WAL 重放幻影三元组）"
    );
    for b in 0..4 {
        assert_eq!(
            batch_pairs(&client, port, b).await,
            expected_pairs(b),
            "批次 {b} 内容 (s,o) 对须与 kill 前一致"
        );
    }
    println!("E2E-021 无幻影：kill 前 {before} == 重启后 {after}");
    server2.crash();
}

// 覆盖:测试设计§4.3 E2E-021 恢复可写（重启后再写新批次 204 + 可查 + 二次崩溃
// 仍存活——恢复后实例可服务，非只读苟活）
#[tokio::test]
async fn disk_serve_reopen_continues_accepting_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let port = free_port();
    let client = http_client();

    let server = KillGuard::spawn(dir.path(), port);
    wait_ready(&client, port).await;
    for b in 0..2 {
        let code = post_update(&client, port, b).await.expect("update send");
        assert_eq!(code, 204, "批次 {b} 应 ack 204");
    }
    server.crash();

    // 第一次重启：恢复后实例须继续接受写入
    let server2 = KillGuard::spawn(dir.path(), port);
    wait_ready(&client, port).await;
    assert_eq!(count_all(&client, port).await, 20, "恢复后水位 2 批×10");
    let code = post_update(&client, port, 2)
        .await
        .expect("post-restart update");
    assert_eq!(code, 204, "恢复后实例须继续接受写入（非只读苟活）");
    assert_eq!(
        batch_pairs(&client, port, 2).await,
        expected_pairs(2),
        "恢复期写入批次写后读可见"
    );
    assert_eq!(count_all(&client, port).await, 30, "写入后水位 3 批×10");
    server2.crash();

    // 第二次重启：恢复期写入的批次同样经 WAL 持久（wal 截断点后续写语义）
    let server3 = KillGuard::spawn(dir.path(), port);
    wait_ready(&client, port).await;
    assert_eq!(
        count_all(&client, port).await,
        30,
        "二次崩溃后恢复期写入仍存活"
    );
    println!("E2E-021 恢复可写：二次崩溃后总量仍 30");
    server3.crash();
}
