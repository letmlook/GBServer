//! 登录失败的限流与审计（B 阶段加固）。
//!
//! 契约保持：登录失败仍回 200 + 业务错误码；新增的是**按「用户名 + 来源 IP」**
//! 的失败限流（超过上限后拒绝，直到窗口过去或登录成功）与**失败审计** ——
//! 此前爆破一个账号在系统里不留任何痕迹。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use dashmap::DashMap;

/// 窗口内的失败上限（按「用户名 + 来源 IP」各算各的）。
pub const LOGIN_MAX_FAILURES: usize = 10;

/// 失败记录的保留窗口；窗口滑过之后计数清零。
pub const LOGIN_WINDOW: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
pub struct LoginRateLimiter {
    attempts: DashMap<String, VecDeque<Instant>>,
}

impl LoginRateLimiter {
    pub fn global() -> &'static LoginRateLimiter {
        static LIMITER: OnceLock<LoginRateLimiter> = OnceLock::new();
        LIMITER.get_or_init(LoginRateLimiter::default)
    }

    fn key(username: &str, ip: &str) -> String {
        format!("{username}\u{1}{ip}")
    }

    /// 登录失败：记一笔。返回当前窗口内的失败次数。
    pub fn record_failure(&self, username: &str, ip: &str) -> usize {
        let mut attempts = self.attempts.entry(Self::key(username, ip)).or_default();
        let now = Instant::now();
        attempts.push_back(now);
        Self::prune(&mut attempts, now);
        attempts.len()
    }

    /// 登录成功：清掉该「用户名 + IP」的失败记录。
    pub fn clear(&self, username: &str, ip: &str) {
        self.attempts.remove(&Self::key(username, ip));
    }

    /// 是否已超过上限（true = 应当拒绝）。顺带清掉窗口外的旧记录。
    pub fn is_limited(&self, username: &str, ip: &str) -> bool {
        let Some(mut attempts) = self.attempts.get_mut(&Self::key(username, ip)) else {
            return false;
        };
        let now = Instant::now();
        Self::prune(&mut attempts, now);
        attempts.len() >= LOGIN_MAX_FAILURES
    }

    /// 滑掉窗口之外的旧记录；调用方持有写锁。
    fn prune(attempts: &mut VecDeque<Instant>, now: Instant) {
        while attempts
            .front()
            .is_some_and(|at| now.duration_since(*at) >= LOGIN_WINDOW)
        {
            attempts.pop_front();
        }
    }
}

/// 来源地址 → 限流用的 IP 字符串（只要 host，不要端口 —— 同一出口 IP 的
/// 不同连接应当共享计数）。
pub fn ip_of(addr: SocketAddr) -> String {
    addr.ip().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter() -> LoginRateLimiter {
        LoginRateLimiter::default()
    }

    #[tokio::test]
    async fn failures_below_the_limit_are_allowed() {
        let limiter = limiter();
        for _ in 0..LOGIN_MAX_FAILURES - 1 {
            limiter.record_failure("alice", "10.0.0.1");
        }
        assert!(!limiter.is_limited("alice", "10.0.0.1"));
    }

    #[tokio::test]
    async fn the_failure_at_the_limit_is_refused() {
        let limiter = limiter();
        for _ in 0..LOGIN_MAX_FAILURES {
            limiter.record_failure("alice", "10.0.0.1");
        }
        assert!(
            limiter.is_limited("alice", "10.0.0.1"),
            "the limit did not engage"
        );
    }

    /// 「用户名 + 来源 IP」各算各的：换个用户或换个出口不受牵连。
    #[tokio::test]
    async fn counters_are_per_username_and_per_ip() {
        let limiter = limiter();
        for _ in 0..LOGIN_MAX_FAILURES {
            limiter.record_failure("alice", "10.0.0.1");
        }
        assert!(!limiter.is_limited("bob", "10.0.0.1"));
        assert!(!limiter.is_limited("alice", "10.0.0.2"));
    }

    #[tokio::test]
    async fn a_successful_login_clears_the_counter() {
        let limiter = limiter();
        for _ in 0..LOGIN_MAX_FAILURES {
            limiter.record_failure("alice", "10.0.0.1");
        }
        limiter.clear("alice", "10.0.0.1");
        assert!(
            !limiter.is_limited("alice", "10.0.0.1"),
            "success did not reset"
        );
    }

    #[tokio::test]
    async fn records_expire_with_the_window() {
        let limiter = limiter();
        for _ in 0..LOGIN_MAX_FAILURES {
            limiter.record_failure("alice", "10.0.0.1");
        }
        // 把唯一一条记录的时刻拨回窗口之前（测试直接操纵内部状态）。
        for mut entry in limiter.attempts.iter_mut() {
            let expired = Instant::now() - LOGIN_WINDOW - Duration::from_secs(1);
            *entry = VecDeque::from(vec![expired]);
        }
        assert!(
            !limiter.is_limited("alice", "10.0.0.1"),
            "records outside the window must not count"
        );
    }

    #[tokio::test]
    async fn the_ip_is_recorded_without_its_port() {
        let addr: SocketAddr = "203.0.113.7:51024".parse().unwrap();
        assert_eq!(ip_of(addr), "203.0.113.7");
    }
}
