//! Issue #149（`RENA-DATASET-08`）：全局内存分配器激活可观测性与高并发小对象分配稳定性回归。
//!
//! 覆盖：
//! 1. 启动真实 `rena serve` 子进程（显式清除 `MALLOC_ARENA_MAX` 环境变量），验证健康探活通过
//!    且 `stderr` 启动日志明确打印当前激活的全局分配器（默认 `allocator=mimalloc`，
//!    `--no-default-features` 回退 `allocator=system`）；
//! 2. 多线程高频小对象分配/释放冒烟，验证全局分配器无竞争死锁、对齐错误或数据损坏。

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::Once;
use std::time::Duration;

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

#[tokio::test]
async fn allocator_smoke_serve_logs_active_allocator_without_malloc_arena_max() {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let port_s = port.to_string();

    let mut child = Command::new(bin)
        .env_remove("MALLOC_ARENA_MAX")
        .args(["serve", "--storage", "memory", "--port", &port_s])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rena serve");

    let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf);
        buf
    });

    let mut guard = KillGuard(child);
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..80 {
        if let Ok(resp) = client.get(format!("{base}/$/ping")).send().await {
            if resp.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "rena serve 未在预期时间内就绪");

    // 主动终止以关闭 stderr 管道并读取完整启动日志
    let _ = guard.0.kill();
    let _ = guard.0.wait();
    let stderr_text = stderr_handle.join().expect("stderr reader thread");

    #[cfg(all(feature = "perf-alloc", unix))]
    let expected = "allocator=\"jemalloc\"";
    #[cfg(all(feature = "perf-alloc", windows))]
    let expected = "allocator=\"mimalloc\"";
    #[cfg(not(all(feature = "perf-alloc", any(unix, windows))))]
    let expected = "allocator=\"system\"";

    assert!(
        stderr_text.contains(expected),
        "预期启动日志包含 `{expected}`，实际 stderr：\n{stderr_text}"
    );
}

#[test]
fn allocator_smoke_multithreaded_small_alloc_churn() {
    let threads: Vec<_> = (0..16)
        .map(|tid| {
            std::thread::spawn(move || {
                let mut acc = 0usize;
                for round in 0..500usize {
                    let mut batch: Vec<String> = Vec::with_capacity(64);
                    for i in 0..64usize {
                        batch.push(format!("urn:rena:alloc:{tid}:{round}:{i}"));
                    }
                    acc = acc.wrapping_add(batch.iter().map(|s| s.len()).sum::<usize>());
                    // 验证 64 字节高对齐堆分配（对齐敏感场景回归，防旧 RUSTSEC-2022-0094 类缺陷）
                    #[repr(align(64))]
                    struct Aligned64([u64; 8]);
                    let boxed = Box::new(Aligned64([tid as u64; 8]));
                    assert_eq!((boxed.as_ref() as *const Aligned64 as usize) % 64, 0);
                    acc = acc.wrapping_add(boxed.0[0] as usize);
                }
                acc
            })
        })
        .collect();

    let total: usize = threads.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(total > 0);
}
