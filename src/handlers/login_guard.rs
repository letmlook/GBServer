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
use redis::{aio::ConnectionManager, AsyncCommands};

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

/// 多实例共用的登录失败限流：有 Redis 时各实例看同一份计数，没配 Redis 或 Redis
/// 出错时回落到本进程的 [`LoginRateLimiter`]。
///
/// 此前计数只在各自进程里：同一个「用户名 + 来源 IP」的失败分散到几台实例上，每台
/// 都到不了上限，多实例部署下等于没有限流。共享计数是固定窗口（自最后一次失败起
/// [`LOGIN_WINDOW`]），与本进程那套的口径一致：窗口内失败到上限就拒绝，登录成功
/// 清零。到达上限之后的尝试在记失败之前就被拒绝，不会续期。
pub struct SharedLoginLimiter<'a> {
    redis: Option<&'a ConnectionManager>,
    local: &'a LoginRateLimiter,
}

impl<'a> SharedLoginLimiter<'a> {
    pub fn new(redis: Option<&'a ConnectionManager>) -> Self {
        Self {
            redis,
            local: LoginRateLimiter::global(),
        }
    }

    fn key(username: &str, ip: &str) -> String {
        format!("gb:login:fail:{username}\u{1}{ip}")
    }

    /// 是否已超过上限（true = 应当拒绝）。
    pub async fn is_limited(&self, username: &str, ip: &str) -> bool {
        let Some(conn) = self.redis else {
            return self.local.is_limited(username, ip);
        };
        let mut conn = conn.clone();
        match conn.get::<_, Option<i64>>(Self::key(username, ip)).await {
            Ok(count) => count.unwrap_or(0) >= LOGIN_MAX_FAILURES as i64,
            Err(error) => {
                tracing::warn!("登录限流读不到共享计数，改按本进程的计数判断: {error}");
                self.local.is_limited(username, ip)
            }
        }
    }

    /// 登录失败：记一笔。返回当前窗口内的失败次数。
    pub async fn record_failure(&self, username: &str, ip: &str) -> usize {
        let Some(conn) = self.redis else {
            return self.local.record_failure(username, ip);
        };
        let mut conn = conn.clone();
        let key = Self::key(username, ip);
        // 计数与续期必须一起生效：只加计数而没续上期，这个键会一直留着，
        // 被"成功登录才清零"的规则锁死。
        let recorded: redis::RedisResult<(i64, bool)> = redis::pipe()
            .atomic()
            .incr(&key, 1_i64)
            .expire(&key, LOGIN_WINDOW.as_secs() as i64)
            .query_async(&mut conn)
            .await;
        match recorded {
            Ok((count, _)) => usize::try_from(count).unwrap_or(usize::MAX),
            Err(error) => {
                tracing::warn!("登录限流写不进共享计数，改记在本进程: {error}");
                self.local.record_failure(username, ip)
            }
        }
    }

    /// 登录成功：共享计数与本进程的记录都清掉。
    pub async fn clear(&self, username: &str, ip: &str) {
        self.local.clear(username, ip);
        if let Some(conn) = self.redis {
            let mut conn = conn.clone();
            let removed: Result<(), _> = conn.del(&Self::key(username, ip)).await;
            if let Err(error) = removed {
                tracing::warn!("登录限流清不掉共享计数: {error}");
            }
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

    /// 没配 Redis：共用的那套就是本进程的那套。
    #[tokio::test]
    async fn without_redis_the_shared_limiter_is_the_local_one() {
        let global = LoginRateLimiter::global();
        global.clear("carol", "10.0.0.3");
        let shared = SharedLoginLimiter::new(None);
        for _ in 0..LOGIN_MAX_FAILURES {
            shared.record_failure("carol", "10.0.0.3").await;
        }
        assert!(shared.is_limited("carol", "10.0.0.3").await);
        assert!(global.is_limited("carol", "10.0.0.3"));
        shared.clear("carol", "10.0.0.3").await;
        assert!(!shared.is_limited("carol", "10.0.0.3").await);
        assert!(!global.is_limited("carol", "10.0.0.3"));
    }

    /// 几个实例（这里是同一个 Redis 上的两个限流器）看同一份计数：一处失败到上限，
    /// 另一处也拒绝；计数带窗口；登录成功在任一处清零。
    #[tokio::test]
    #[ignore = "requires TEST_REDIS_URL pointing at an isolated database, e.g. redis://127.0.0.1:6379/15"]
    async fn instances_share_the_failure_count_through_redis() {
        use redis::AsyncCommands;
        let url = std::env::var("TEST_REDIS_URL").expect("TEST_REDIS_URL is required");
        let client = redis::Client::open(url.as_str()).unwrap();
        let conn = ConnectionManager::new(client).await.unwrap();
        let first = SharedLoginLimiter::new(Some(&conn));
        let second = SharedLoginLimiter::new(Some(&conn));
        let mut admin = conn.clone();
        let key = SharedLoginLimiter::key("dave", "10.0.0.4");
        let _: () = admin.del(&key).await.unwrap();
        let global = LoginRateLimiter::global();
        global.clear("dave", "10.0.0.4");

        for _ in 0..LOGIN_MAX_FAILURES {
            first.record_failure("dave", "10.0.0.4").await;
        }
        // 计数在 Redis 里，不在任何一个进程的内存里。
        assert!(!global.is_limited("dave", "10.0.0.4"));
        assert!(global
            .attempts
            .get(&LoginRateLimiter::key("dave", "10.0.0.4"))
            .is_none());
        let count: i64 = admin.get(&key).await.unwrap();
        assert_eq!(count, LOGIN_MAX_FAILURES as i64);
        let ttl: i64 = admin.ttl(&key).await.unwrap();
        assert!(ttl > 0 && ttl <= LOGIN_WINDOW.as_secs() as i64, "ttl {ttl}");
        assert!(second.is_limited("dave", "10.0.0.4").await);
        assert!(!second.is_limited("dave", "10.0.0.5").await);

        second.clear("dave", "10.0.0.4").await;
        assert!(!first.is_limited("dave", "10.0.0.4").await);
        let left: Option<i64> = admin.get(&key).await.unwrap();
        assert_eq!(left, None);
    }

    #[tokio::test]
    async fn the_ip_is_recorded_without_its_port() {
        let addr: SocketAddr = "203.0.113.7:51024".parse().unwrap();
        assert_eq!(ip_of(addr), "203.0.113.7");
    }
}
