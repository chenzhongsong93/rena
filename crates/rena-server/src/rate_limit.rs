//! 速率限制器（批 AL ADR-AL1，rena-server 第三个真实模块）：实现
//! rena_fuseki::rate_limit::RateLimitPolicy——手滚**滑动窗口日志**限流，
//! 零新依赖（整数时间戳记账，无 f64 令牌桶浮点语义）。
//!
//! **形态裁决（ADR-AL1）**：滑动窗口日志（sliding window log）——每 key
//! 一条 `VecDeque<Instant>` 记录**已放行**请求时刻（被拒请求不记账 →
//! 每 key 内存上界 = limit × 16B），双窗判定：
//! - 主窗（CLI `--rate-limit N` ↔ 60s 内 ≤ N 次——精确「任意滚动 60s 段
//!   至多 N 次」语义，无固定窗口整点突变）；
//! - 突发窗（CLI `--rate-limit-burst B` ↔ 1s 内 ≤ B 次；缺省 B = N =
//!   不单独收紧突发——单窗退化形态）。
//!
//! 两窗同时检、任一超限即拒；Retry-After = 绑定约束的最早释放时刻
//! （主窗绑定时其等待 ≥ 突发窗等待 ≤1s，单值即安全）。
//!
//! **可测试性**：窗口时长经 `with_windows` 公开注入（测试用 ~百 ms 小窗
//! 快速跨窗验证，无需假时钟后门）；时间源 = `Instant`（单调钟，真实流逝）。
//!
//! **fail-open 注记**：限流是可用性护栏而非安全边界——锁毒化（panic
//! 传染）时放行不记账。残留 key 清理：refund 后 deque 空即摘键；不再
//! 到访的 key 残留 ≤ limit 条时间戳（有界，分布式/持久化计数归外部项，
//! 台账 §残余）。

use rena_fuseki::rate_limit::RateLimitPolicy;
use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;
use std::time::{Duration, Instant};

/// 滑动窗口日志限流器（批 AL ADR-AL1）
#[derive(Debug)]
pub struct RateLimiter {
    /// 主窗上限（滚动 window 内至多放行 limit 次）
    limit: usize,
    /// 主窗时长（CLI 60s；测试注入小窗）
    window: Duration,
    /// 突发窗上限（滚动 burst_window 内至多放行 burst 次；缺省 = limit）
    burst: usize,
    /// 突发窗时长（缺省 1s）
    burst_window: Duration,
    /// key → 已放行时刻日志（ip:{addr} / u:{tenant}:{user}）
    map: RwLock<HashMap<String, VecDeque<Instant>>>,
}

impl RateLimiter {
    /// 每分钟 limit 次形态（CLI `--rate-limit N [--rate-limit-burst B]`
    /// 装配面：主窗 60s + 突发窗 1s，B 缺省 = N——单窗退化，ADR-AL1 钉版）
    pub fn per_minute(limit: usize, burst: usize) -> Result<Self, String> {
        Self::with_windows(
            limit,
            Duration::from_secs(60),
            burst,
            Duration::from_secs(1),
        )
    }

    /// 全参构造（测试注入面：窗口时长可缩小实现快速跨窗验证）。校验
    /// fail-fast：limit/burst ≥ 1、window/burst_window 非零且突发窗 ≤ 主窗
    pub fn with_windows(
        limit: usize,
        window: Duration,
        burst: usize,
        burst_window: Duration,
    ) -> Result<Self, String> {
        if limit == 0 || burst == 0 {
            return Err(format!(
                "limit/burst 须 ≥ 1（收到 limit={limit}, burst={burst}）"
            ));
        }
        if window.is_zero() || burst_window.is_zero() {
            return Err("window/burst_window 须非零".to_string());
        }
        if burst_window > window {
            return Err(format!(
                "突发窗（{burst_window:?}）不可长于主窗（{window:?}）"
            ));
        }
        Ok(Self {
            limit,
            window,
            burst,
            burst_window,
            map: RwLock::new(HashMap::new()),
        })
    }

    /// 主窗最早放行时刻的剩余等待（调用方保证 deque 已裁剪且非空——
    /// 裁剪后剩余时刻恒 > now - window，故 t + window > now，checked 防御）
    fn wait_main(&self, oldest: Instant, now: Instant) -> Duration {
        oldest
            .checked_add(self.window)
            .and_then(|t| t.checked_duration_since(now))
            .unwrap_or(Duration::ZERO)
    }

    /// 突发窗最早放行时刻的剩余等待
    fn wait_burst(&self, oldest: Instant, now: Instant) -> Duration {
        oldest
            .checked_add(self.burst_window)
            .and_then(|t| t.checked_duration_since(now))
            .unwrap_or(Duration::ZERO)
    }
}

impl RateLimitPolicy for RateLimiter {
    /// 记账并判定（原子：单写锁内完成裁剪 + 双窗计数 + 记录）。Ok 返回
    /// 记账时刻（refund 令牌）；Err = 距下次放行的等待时长
    fn hit(&self, key: &str) -> Result<Instant, Duration> {
        let now = Instant::now();
        // fail-open：锁毒化（上游 panic 传染）时放行不记账——限流为可用性
        // 护栏非安全边界（ADR-AL1 注记）
        let Ok(mut map) = self.map.write() else {
            return Ok(now);
        };
        let q = map.entry(key.to_string()).or_default();
        // 裁剪主窗外时刻（单调钟 + checked_sub：window ≤ 60s 恒 Some——
        // 防御性 None 跳过裁剪）
        if let Some(cutoff) = now.checked_sub(self.window) {
            while q.front().is_some_and(|t| *t <= cutoff) {
                q.pop_front();
            }
        }
        // 主窗判定（deque 裁剪后长度 = 主窗内已放行数）
        if q.len() >= self.limit {
            let wait = self.wait_main(q.front().copied().unwrap_or(now), now);
            return Err(wait);
        }
        // 突发窗判定（突发窗内已放行数 = 尾段计数——deque 时刻单调递增）
        if let Some(b_cutoff) = now.checked_sub(self.burst_window) {
            let in_burst = q.iter().rev().take_while(|t| **t > b_cutoff).count();
            if in_burst >= self.burst {
                // 突发窗内最早时刻（尾段最后一个计数位）
                let oldest_burst = q.iter().rev().nth(in_burst - 1).copied().unwrap_or(now);
                return Err(self.wait_burst(oldest_burst, now));
            }
        }
        q.push_back(now);
        Ok(now)
    }

    /// 退还一笔记账（rena-fuseki ip 层认证成功路径；移除该时刻的首次
    /// 出现——refund 令牌即 hit 返回值，同值精确匹配）。deque 归空即摘键
    /// （残留 key 清理，模块注释）
    fn refund(&self, key: &str, at: Instant) {
        let Ok(mut map) = self.map.write() else {
            return; // fail-open 同 hit
        };
        if let Some(q) = map.get_mut(key) {
            if let Some(pos) = q.iter().position(|t| *t == at) {
                q.remove(pos);
            }
            if q.is_empty() {
                map.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MAL1：双窗判定主形态——limit 放行、超限拒、跨窗（小窗注入）恢复
    #[test]
    fn sliding_window_admit_reject_recover() {
        let limiter =
            RateLimiter::with_windows(2, Duration::from_millis(200), 2, Duration::from_millis(50))
                .expect("参数合法");
        assert!(limiter.hit("k").is_ok());
        assert!(limiter.hit("k").is_ok());
        let err = limiter.hit("k").expect_err("主窗超限");
        // 等待 ≤ 200ms（Retry-After 语义：距下次放行）
        assert!(err <= Duration::from_millis(200), "主窗等待 {err:?}");
        assert!(err > Duration::ZERO);
        // 其他 key 不受影响（per-key 隔离）
        assert!(limiter.hit("other").is_ok());
        // 跨窗恢复（睡 250ms > 主窗 200ms——时刻全部滑出主窗）
        std::thread::sleep(Duration::from_millis(250));
        assert!(limiter.hit("k").is_ok(), "跨窗后放行恢复");
    }

    /// MAL2：突发窗独立判定——主窗余量充足时突发窗先行拦（B < N 形态）
    #[test]
    fn burst_window_binds_before_main() {
        let limiter =
            RateLimiter::with_windows(10, Duration::from_millis(400), 2, Duration::from_millis(80))
                .expect("参数合法");
        assert!(limiter.hit("k").is_ok());
        assert!(limiter.hit("k").is_ok());
        let err = limiter.hit("k").expect_err("突发窗拦（主窗 10 次未到）");
        assert!(
            err <= Duration::from_millis(80),
            "突发窗等待 ≤80ms：{err:?}"
        );
        // 突发窗滑过后主窗仍放行（主窗计数 2 < 10）
        std::thread::sleep(Duration::from_millis(100));
        assert!(limiter.hit("k").is_ok(), "突发窗滑过恢复");
    }

    /// MAL3：refund 退还 + 归空摘键（ip 层认证成功路径的净记账语义）
    #[test]
    fn refund_restores_budget_and_prunes_key() {
        let limiter =
            RateLimiter::with_windows(1, Duration::from_secs(60), 1, Duration::from_secs(1))
                .expect("参数合法");
        let at = limiter.hit("k").expect("首笔放行");
        assert!(limiter.hit("k").is_err(), "limit=1 已满");
        limiter.refund("k", at);
        let at2 = limiter.hit("k").expect("退还后预算恢复");
        // refund 不存在的 key/时刻 = 无操作（防御性）
        limiter.refund("ghost", at);
        limiter.refund("k", Instant::now());
        // 归空摘键面：末笔退还后内部 map 为空（残留 key 清理）
        limiter.refund("k", at2);
        assert!(limiter.map.read().unwrap().is_empty());
    }

    /// MAL4：构造校验 fail-fast（零值/突发窗长于主窗）
    #[test]
    fn constructor_validation() {
        assert!(
            RateLimiter::with_windows(0, Duration::from_secs(60), 0, Duration::from_secs(1))
                .is_err()
        );
        assert!(RateLimiter::with_windows(1, Duration::ZERO, 1, Duration::from_secs(1)).is_err());
        assert!(
            RateLimiter::with_windows(1, Duration::from_millis(50), 1, Duration::from_secs(1))
                .is_err(),
            "突发窗长于主窗拒"
        );
        assert!(RateLimiter::per_minute(60, 60).is_ok());
    }
}
