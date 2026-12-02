use anyhow::Result;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub redis: Option<RedisConfig>,
    pub jwt: JwtConfig,
    #[serde(alias = "staticDir")]
    pub static_dir: Option<String>,
    #[serde(alias = "userSettings")]
    pub user_settings: Option<UserSettings>,
    pub sip: Option<SipConfig>,
    pub zlm: Option<ZlmConfig>,
    pub map: Option<MapConfig>,
    pub jt1078: Option<Jt1078Config>,
    /// Phase 7.2: cluster / node-discovery config. When `single_node_mode = true`,
    /// cluster checks are skipped (Redis fallback to local node only).
    #[serde(default)]
    pub cluster: ClusterAppConfig,
    /// Phase 7.4: audit middleware config. When disabled, no audit log is written.
    #[serde(default)]
    pub audit: AuditConfig,
    /// 日志保留策略（后台定时任务消费）。
    ///
    /// 此前 `audit.retention_days` 是**死配置** —— 定义了却没有任何代码读取，
    /// `gb_audit_log` / `gb_log` 两张表**无限增长**（实测 e2e 共享库：
    /// 审计 19 万行、系统日志 6.8 万行，库文件 49MB）。
    #[serde(default)]
    pub log: LogConfig,
    /// E2: 跨节点 RPC 配置（[rpc] 段落）。peer_endpoints 非空时启用 HTTP RPC
    /// 出站传输（POST 各对端 /api/rpc）；Redis 可用时自动叠加 Redis Pub/Sub
    /// 传输，两者可并存。node_id 缺省复用 cluster.node_id。
    #[serde(default)]
    pub rpc: RpcAppConfig,
    /// 安全相关开关（B47）。`strict` 与 JWT 弱密钥检查共用
    /// `GBSERVER__SECURITY__STRICT` 环境变量，不走配置文件。
    #[serde(default)]
    pub security: SecurityConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Jt1078Config {
    /// Session inactivity timeout in milliseconds
    pub timeout_ms: Option<u64>,
    /// Retransmit wait window in milliseconds
    pub retransmit_wait_ms: Option<u64>,
    /// Optional HTTP hook URL to notify about missing sequences
    pub retransmit_hook_url: Option<String>,
    /// TCP listen port for JT1078 (default 60000)
    pub tcp_port: Option<u16>,
    /// UDP listen port for JT1078 (default 60000)
    pub udp_port: Option<u16>,
    /// 是否强制终端鉴权（JT/T 808 0x0102）。
    ///
    /// * `false`（默认，宽松）：终端不鉴权也能用 —— 大量真实终端与本仓库的模拟器
    ///   都不会回 0x0102。
    /// * `true`（强制）：终端必须先通过 0x0102 鉴权才算注册成功；鉴权码不匹配的
    ///   终端不登记为在线。
    #[serde(default)]
    pub auth_required: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub port: u16,
    /// 云录像 ZIP 打包产物的落地目录，通过 `/downloads/<file>` 对外提供下载。
    /// 相对路径按进程工作目录解析（要求从仓库根目录启动）。默认 `./data/downloads`。
    #[serde(default)]
    pub download_dir: Option<String>,
    /// 通道缩略图（抓图）的落地目录。
    ///
    /// 抓图从活流里取一帧，流停了就再也拿不到同一帧；不落盘的话前端每次
    /// 刷新页面缩略图都会丢。这里持久化 JPEG，页面加载时直接读盘返回，
    /// 既不用唤醒设备、也不用等 ZLM 解码。默认 `./data/snapshots`。
    #[serde(default)]
    pub snapshot_dir: Option<String>,
    /// 录像文件根目录。当 `gb_cloud_record.file_path` 在本机不存在时，
    /// 会用该记录的文件名到本目录下再找一次 —— 用于 ZLM 与 GBServer
    /// 容器内挂载点不同（但共享卷）的部署。默认不启用。
    #[serde(default)]
    pub record_root: Option<String>,
    /// 录像计划「定时截图」的间隔（秒）。调度器一分钟一轮，实际取帧落在
    /// 「不早于这个秒数的下一轮」。默认 300；配置值夹到 10 秒 … 1 天。
    #[serde(default)]
    pub timed_snapshot_interval_secs: Option<u64>,
    /// 定时截图的保留天数（从今天往前数，含今天），由日志保留清理任务按
    /// `log.cleanup_interval_hours` 的节奏清理。0 = 不清理。默认 30。
    #[serde(default)]
    pub timed_snapshot_retention_days: Option<u32>,
}

impl ServerConfig {
    /// 定时截图默认 5 分钟一帧
    pub const DEFAULT_TIMED_SNAPSHOT_INTERVAL_SECS: u64 = 300;
    /// 定时截图默认保留 30 天
    pub const DEFAULT_TIMED_SNAPSHOT_RETENTION_DAYS: u32 = 30;

    /// ZIP 打包产物目录（解析默认值）
    pub fn effective_download_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(
            self.download_dir
                .clone()
                .unwrap_or_else(|| "./data/downloads".to_string()),
        )
    }

    /// 通道缩略图目录（解析默认值）
    pub fn effective_snapshot_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(
            self.snapshot_dir
                .clone()
                .unwrap_or_else(|| "./data/snapshots".to_string()),
        )
    }

    /// 定时截图间隔（秒）：没配用默认值，配了也夹到 10 秒 … 1 天 ——
    /// 比 10 秒还密没有意义（调度器一分钟才看一次），超过一天等于关掉却还占着开关。
    pub fn effective_timed_snapshot_interval_secs(&self) -> u64 {
        self.timed_snapshot_interval_secs
            .unwrap_or(Self::DEFAULT_TIMED_SNAPSHOT_INTERVAL_SECS)
            .clamp(10, 86_400)
    }

    /// 定时截图保留天数；0 表示不清理
    pub fn effective_timed_snapshot_retention_days(&self) -> u32 {
        self.timed_snapshot_retention_days
            .unwrap_or(Self::DEFAULT_TIMED_SNAPSHOT_RETENTION_DAYS)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    pub url: String,
    /// SQLite 模式下允许的最大设备数；超过则拒绝新设备注册。
    /// 默认 500；超出需迁移到 PostgreSQL/MySQL。
    /// PG/MySQL 后端忽略此字段。
    #[serde(default)]
    pub sqlite_max_devices: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RedisConfig {
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JwtConfig {
    pub secret: String,
    /// **普通会话**的 token 有效期（分钟）—— 对应登录页不勾"记住我"。
    /// 前端此时写的是 session cookie（关浏览器即失效），所以这个值应该
    /// cover 一个工作时段，默认 12 小时。
    pub expiration_minutes: i64,
    /// **勾了「记住我」**时的 token 有效期（分钟），默认 7 天。
    ///
    /// 必须与前端 cookie 的 `expires: 7` 对齐：此前只有
    /// `expiration_minutes = 30` 一个旋钮，勾了"7 天免登录"也只是 cookie
    /// 活 7 天 —— **token 30 分钟就过期了**，之后每个请求都 401，
    /// 前端弹"登录已到期，是否重新登录"。用户常在重启后端后第一次发请求时
    /// 撞上这个时间点，于是误以为是"重启导致登录失效"。
    #[serde(default = "default_remember_expiration_minutes")]
    pub remember_expiration_minutes: i64,
}

fn default_remember_expiration_minutes() -> i64 {
    7 * 24 * 60
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserSettings {
    pub server_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SipConfig {
    pub enabled: bool,
    pub ip: String,
    pub port: u16,
    /// SIP **TCP** 监听端口。
    ///
    /// 国标设备只配置"平台的 IP + 端口 + 传输方式"，用同一个端口选 TCP 或
    /// UDP。因此默认与 `port` 相同（5060）；单独放到 5061 会让以
    /// TCP + 5060 配置的设备连不上。
    pub tcp_port: u16,
    /// 是否启用 SIP TCP 监听（默认 true）。
    ///
    /// `SipServer::tcp_enabled` 曾硬编码 false 且 `set_tcp_enabled` 从未被
    /// 调用 —— TCP 监听器**从未启动**，TCP 设备在 UDP 端口上收不到任何东西
    /// 也就无法注册，而 TCP 的解析/分帧/响应回程代码全都白写了。
    #[serde(default = "default_true")]
    pub tcp_enabled: bool,
    /// 入站 INVITE 是否要求来电方身份可信（默认 true，B50）。
    ///
    /// * 设备呼入（含对讲回呼）：设备须有已登记的信令地址，且 INVITE 的来源 IP
    ///   与之一致 —— 与 Keepalive 的闸门同一口径（地址只由带摘要鉴权的 REGISTER 写入）；
    /// * 上级平台点播本级通道：来电方须是已配置的上级平台（按其国标 ID）。
    ///
    /// 关闭后回到旧行为：任何能访问 SIP 端口的主机发一条 INVITE 就能让平台开收流端口，
    /// 只剩端口池上限和超时清理兜底。只有设备的 INVITE 确实来自与注册不同的地址时才关闭。
    #[serde(default = "default_true")]
    pub require_registered_invite: bool,
    /// **实际绑定**的地址，可通过 `sip.bind_ip` / `GBSERVER__SIP__BIND_IP` 配置。
    ///
    /// `ip` 同时承担两个角色会出问题：它既要写进 Via/Contact/SDP 对外通告，
    /// 又被拿来 `bind`。若把通配地址 `0.0.0.0` 解析成局域网 IP 后直接拿去
    /// 绑定，就会**只监听那一块网卡**（本机回环、其它网段的设备都连不上），
    /// 而且 DHCP 换 IP 后启动直接失败。
    ///
    /// 因此：`ip` = 对外通告地址；`bind_ip` = 绑定地址（缺省等于 `ip`）。
    /// Docker 桥接部署须明确分离：`ip` 写设备可达的宿主 IPv4，
    /// `bind_ip` 写容器内的 `0.0.0.0`。
    #[serde(default)]
    pub bind_ip: Option<String>,
    pub device_id: String,
    /// SIP 用户名：本平台向上级 / 下级平台发起级联注册时使用的 SIP 账号。
    ///
    /// 与 `device_id`（20 位国标编码，作为本平台 SIP 服务器标识）的区别：
    ///  - `device_id` 是平台本身的身份（告诉设备/外部「我是谁」）
    ///  - `username` 是平台登录外部 SIP 网络用的账号（告诉外部「我用什么名字登录」）
    /// 实际部署中通常是 `admin` / `gbserver-001` 这种可读名；
    /// 若留空则降级为 `device_id`，兼容旧配置。
    #[serde(default)]
    pub username: Option<String>,
    pub password: String,
    pub realm: String,
    pub keepalive_timeout: u64,
    pub register_timeout: u64,
    pub charset: String,
    pub sdp_ip: Option<String>,
    pub stream_ip: Option<String>,
    pub stream_reconnect: Option<StreamReconnectConfig>,
    pub heartbeat: Option<HeartbeatConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StreamReconnectConfig {
    pub enabled: bool,
    pub max_retries: u32,
    pub retry_interval_secs: u64,
}

impl Default for StreamReconnectConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            retry_interval_secs: 5,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HeartbeatConfig {
    pub timeout_multiplier: u32,
    pub check_interval_secs: u64,
    /// 设备延迟探针间隔（秒）。平台每一轮向**在线设备**各发一条 SIP
    /// MESSAGE 探针，用设备回的 200 OK 结算一次往返延迟（「国标设备」
    /// 列表的「延迟」列）。0 = 关闭探针（该列显示"未启用"）。
    ///
    /// 为什么与 `check_interval_secs` 分开：心跳检查 10s 一次、且承担
    /// 「判离线」职责，必须保持轻量；探针的发送量随设备数线性增长，
    /// 得有自己的节拍。
    #[serde(default = "default_latency_probe_interval_secs")]
    pub latency_probe_interval_secs: u64,
    /// 单次探针等待响应的超时（毫秒）。超时记一次丢包。
    /// 应当明显小于 `latency_probe_interval_secs`，否则探针会在下一轮
    /// 开始前就被误判超时。
    #[serde(default = "default_latency_probe_timeout_ms")]
    pub latency_probe_timeout_ms: u64,
}

fn default_latency_probe_interval_secs() -> u64 {
    15
}
fn default_latency_probe_timeout_ms() -> u64 {
    5000
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            timeout_multiplier: 3,
            check_interval_secs: 10,
            latency_probe_interval_secs: default_latency_probe_interval_secs(),
            latency_probe_timeout_ms: default_latency_probe_timeout_ms(),
        }
    }
}

impl Default for SipConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ip: "0.0.0.0".to_string(),
            port: 5060,
            tcp_port: 5060,
            tcp_enabled: true,
            require_registered_invite: true,
            bind_ip: None,
            device_id: "34020000002000000001".to_string(),
            username: None,
            password: "admin123".to_string(),
            realm: "3402000000".to_string(),
            keepalive_timeout: 30,
            register_timeout: 3600,
            charset: "UTF-8".to_string(),
            sdp_ip: None,
            stream_ip: None,
            stream_reconnect: None,
            heartbeat: None,
        }
    }
}

#[cfg(test)]
mod sip_config_tests {
    #[test]
    fn advertised_ip_and_bind_ip_can_be_configured_independently() {
        let sip: super::SipConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "ip": "192.0.2.10",
            "bind_ip": "0.0.0.0",
            "port": 5060,
            "tcp_port": 5060,
            "device_id": "34020000002000000001",
            "password": "test-password",
            "realm": "3402000000",
            "keepalive_timeout": 30,
            "register_timeout": 3600,
            "charset": "UTF-8",
            "sdp_ip": null,
            "stream_ip": null,
            "stream_reconnect": null,
            "heartbeat": null
        }))
        .expect("SIP configuration should accept a separate bind address");
        assert_eq!(sip.ip, "192.0.2.10");
        assert_eq!(sip.bind_ip.as_deref(), Some("0.0.0.0"));
        // 旧配置文件里没有这一项：入站 INVITE 闸门默认开启。
        assert!(sip.require_registered_invite);
    }

    /// `[sip] require_registered_invite` 默认开，显式写 false 才关；
    /// 仓库自带的配置文件不能悄悄把它关掉。
    #[test]
    fn require_registered_invite_defaults_to_true_and_can_be_switched_off() {
        assert!(super::SipConfig::default().require_registered_invite);
        let mut off = serde_json::json!({
            "enabled": true,
            "ip": "192.0.2.10",
            "port": 5060,
            "tcp_port": 5060,
            "device_id": "34020000002000000001",
            "password": "test-password",
            "realm": "3402000000",
            "keepalive_timeout": 30,
            "register_timeout": 3600,
            "charset": "UTF-8"
        });
        off["require_registered_invite"] = serde_json::json!(false);
        let sip: super::SipConfig = serde_json::from_value(off).unwrap();
        assert!(!sip.require_registered_invite);

        let shipped = include_str!("../config/application.toml");
        assert!(
            shipped
                .lines()
                .any(|line| line.trim() == "require_registered_invite = true"),
            "the shipped configuration must keep the INVITE gate on"
        );
    }
}

#[cfg(test)]
mod server_config_tests {
    use super::ServerConfig;

    fn server(json: serde_json::Value) -> ServerConfig {
        serde_json::from_value(json).expect("server configuration should parse")
    }

    /// 旧配置文件里没有定时截图这两项：默认 5 分钟一帧、保留 30 天。
    #[test]
    fn timed_snapshot_settings_have_defaults() {
        let cfg = server(serde_json::json!({ "port": 18080 }));
        assert_eq!(cfg.effective_timed_snapshot_interval_secs(), 300);
        assert_eq!(cfg.effective_timed_snapshot_retention_days(), 30);
    }

    /// 间隔夹到 10 秒 … 1 天（调度器一分钟才看一次，比 10 秒更密没有意义）；
    /// 保留 0 天表示不清理，原样保留。
    #[test]
    fn timed_snapshot_interval_is_clamped_and_zero_retention_is_kept() {
        let cfg = server(serde_json::json!({
            "port": 18080,
            "timed_snapshot_interval_secs": 1,
            "timed_snapshot_retention_days": 0,
        }));
        assert_eq!(cfg.effective_timed_snapshot_interval_secs(), 10);
        assert_eq!(cfg.effective_timed_snapshot_retention_days(), 0);

        let cfg = server(serde_json::json!({ "port": 18080, "timed_snapshot_interval_secs": 120 }));
        assert_eq!(cfg.effective_timed_snapshot_interval_secs(), 120);

        let cfg =
            server(serde_json::json!({ "port": 18080, "timed_snapshot_interval_secs": u64::MAX }));
        assert_eq!(cfg.effective_timed_snapshot_interval_secs(), 86_400);
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZlmServerConfig {
    pub id: String,
    pub ip: String,
    pub http_port: u16,
    pub https_port: Option<u16>,
    pub secret: String,
    pub enabled: bool,
    pub hook_url: Option<String>,
    /// 设备→平台收流端口范围（下发给 ZLM 的 `rtp_proxy.port_range`）。
    /// **必须与 ZLM 容器对外发布的 UDP 端口范围一致**，否则媒体发到未映射的
    /// 端口上，表现为"INVITE 成功但永远收不到流"。
    #[serde(default)]
    pub rtp_port_range: Option<String>,
    /// 平台→上级平台推流端口范围（旧版 ZLM 的 `send_rtp.port_range`；
    /// 新版统一走 `rtp_proxy.port_range`）。
    #[serde(default)]
    pub send_rtp_port_range: Option<String>,
    /// **WebRTC 对外通告 IP**（下发 ZLM 的 `rtc.externIP`）。
    ///
    /// 浏览器拿到的 ICE 候选来自 ZLM。容器/桥接网络下 ZLM 只会通告自己的
    /// 内网地址（实测 Docker 里是 `172.18.0.2`），宿主浏览器根本连不上 ——
    /// 表现为 `iceConnectionState` 永远停在 `checking`、一个字节都收不到。
    ///
    /// * **ZLM 用 host 网络部署**（`docker-compose.yml` 默认）→ 不需要填，
    ///   ZLM 通告的就是宿主真实网卡地址；
    /// * **ZLM 在桥接/容器里，浏览器在宿主或外网** → 必须填宿主可达地址
    ///   （本机调试填 `127.0.0.1`，服务器填公网 IP 或域名），
    ///   节点上线时由健康检查回读校验下发结果。
    #[serde(default)]
    pub rtc_extern_ip: Option<String>,
}

/// ZLM 节点健康检查配置（Phase 4 follow-up）
///
/// 控制 `media_node::health_check_loop` 的行为：
/// - `timeout_secs`：单次 keepalive 超时阈值（默认 30s）
/// - `grace_count`：连续 N 次健康检查都判定超时才真正切 offline（默认 3）
/// - `check_interval_secs`：loop 间隔（默认 10s）
#[derive(Debug, Clone, Deserialize)]
pub struct ZlmKeepaliveConfig {
    #[serde(default = "default_keepalive_timeout_secs")]
    pub timeout_secs: i64,
    #[serde(default = "default_keepalive_grace_count")]
    pub grace_count: i32,
    #[serde(default = "default_keepalive_check_interval_secs")]
    pub check_interval_secs: u64,
}

fn default_keepalive_timeout_secs() -> i64 {
    30
}
fn default_keepalive_grace_count() -> i32 {
    3
}
fn default_keepalive_check_interval_secs() -> u64 {
    10
}

impl Default for ZlmKeepaliveConfig {
    fn default() -> Self {
        Self {
            timeout_secs: default_keepalive_timeout_secs(),
            grace_count: default_keepalive_grace_count(),
            check_interval_secs: default_keepalive_check_interval_secs(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZlmConfig {
    pub servers: Vec<ZlmServerConfig>,
    pub stream_timeout: u64,
    pub hook_enabled: bool,
    pub hook_url: String,
    /// Treat HLS as a recording that prevents no-reader cleanup.
    #[serde(default = "default_true")]
    pub idle_hls_is_recording: bool,
    /// ZLM 的收流超时（节点上的 `rtp_proxy.timeoutSec`）：收流端口开了这么久还没有
    /// RTP，ZLM 才会发 `on_rtp_server_timeout`。收流超时回调比这更早到，只可能属于
    /// 之前用同一个端口的会话。
    ///
    /// 不能大于节点上实际的超时时长，否则当前会话真正超时的回调会被当成旧的。
    /// 节点上配得更小的话，健康检查会告警。
    #[serde(default = "default_rtp_server_timeout_secs")]
    pub rtp_server_timeout_secs: u64,
    /// Phase 4 follow-up: 节点健康检查配置（可从 [zlm.keepalive] 覆盖）
    #[serde(default)]
    pub keepalive: ZlmKeepaliveConfig,
}

impl Default for ZlmConfig {
    fn default() -> Self {
        Self {
            servers: vec![ZlmServerConfig {
                id: "zlmediakit-1".to_string(),
                ip: "127.0.0.1".to_string(),
                http_port: 8080,
                https_port: None,
                secret: "035c73f7-bb6b-4889-a715-d9eb2d1925cc".to_string(),
                enabled: true,
                hook_url: None,
                rtp_port_range: None,
                send_rtp_port_range: None,
                rtc_extern_ip: None,
            }],
            stream_timeout: 10,
            hook_enabled: true,
            hook_url: "http://127.0.0.1:18080/api/zlm/hook".to_string(),
            idle_hls_is_recording: true,
            rtp_server_timeout_secs: default_rtp_server_timeout_secs(),
            keepalive: ZlmKeepaliveConfig::default(),
        }
    }
}

/// ZLM 收流超时的默认值：ZLMediaKit 的出厂值，也是 `docker/zlm/config.ini` 里的取值。
pub const DEFAULT_RTP_SERVER_TIMEOUT_SECS: u64 = 15;

fn default_rtp_server_timeout_secs() -> u64 {
    DEFAULT_RTP_SERVER_TIMEOUT_SECS
}

pub fn load_config() -> Result<AppConfig> {
    let base = config::Config::builder()
        .add_source(config::File::with_name("config/application").required(false))
        .add_source(config::Environment::with_prefix("GBSERVER").separator("__"));

    let mut cfg: AppConfig = base.build()?.try_deserialize()?;
    // config::Environment represents `servers__0` as a map, while TOML
    // `[[zlm.servers]]` deserializes as a sequence. Keep Compose overrides
    // scalar and apply them after the TOML/config merge.
    if let Some(server) = cfg.zlm.as_mut().and_then(|zlm| zlm.servers.first_mut()) {
        if let Ok(ip) = std::env::var("GBSERVER_ZLM_PRIMARY_IP") {
            if !ip.is_empty() {
                server.ip = ip;
            }
        }
        if let Ok(port) = std::env::var("GBSERVER_ZLM_PRIMARY_HTTP_PORT") {
            if !port.is_empty() {
                server.http_port = port.parse()?;
            }
        }
        if let Ok(hook_url) = std::env::var("GBSERVER_ZLM_PRIMARY_HOOK_URL") {
            if !hook_url.is_empty() {
                server.hook_url = Some(hook_url);
            }
        }
        if let Ok(rtc_ip) = std::env::var("GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP") {
            server.rtc_extern_ip = (!rtc_ip.is_empty()).then_some(rtc_ip);
        }
        // B47：compose 必填的 ZLM 密钥（与发给 ZLM 容器的是同一个值）。
        if let Ok(secret) = std::env::var("GBSERVER_ZLM_PRIMARY_SECRET") {
            if !secret.is_empty() {
                server.secret = secret;
            }
        }
    }
    Ok(cfg)
}

/// B47：管理员口令通过 `GBSERVER__SECURITY__ADMIN_PASSWORD` 注入（compose 必填），
/// 启动时应用到种子 admin 行；STRICT 模式下库里还是默认口令且未配置时拒绝启动。
#[derive(Debug, Clone, Deserialize, Default)]
pub struct SecurityConfig {
    #[serde(default)]
    pub admin_password: Option<String>,
    /// CORS 来源白名单（B 阶段加固）。None / 空 = 维持现状放行全部（默认）；
    /// 给出值时只放行名单内的 Origin。前端与后端同源部署时无需配置。
    #[serde(default)]
    pub cors_origins: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MapConfig {
    /// 天地图 API Key
    pub tianditu_key: Option<String>,
    /// 地图中心经度
    pub center_lng: Option<f64>,
    /// 地图中心纬度
    pub center_lat: Option<f64>,
    /// 默认缩放级别
    pub zoom: Option<i32>,
    /// 坐标系: WGS84 或 GCJ02
    pub coord_sys: Option<String>,
}

/// Phase 7.2: 集群/节点发现配置（来自 [cluster] 段落）。
#[derive(Debug, Clone, Deserialize)]
pub struct ClusterAppConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_cluster_single_node")]
    pub single_node_mode: bool,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub addr: String,
    #[serde(default = "default_cluster_role")]
    pub role: String,
    #[serde(default = "default_cluster_heartbeat_interval")]
    pub heartbeat_interval_secs: u64,
    #[serde(default = "default_cluster_heartbeat_ttl")]
    pub heartbeat_ttl_secs: u64,
}

fn default_cluster_single_node() -> bool {
    true
}
fn default_cluster_role() -> String {
    "primary".to_string()
}
fn default_cluster_heartbeat_interval() -> u64 {
    10
}
fn default_cluster_heartbeat_ttl() -> u64 {
    60
}

impl Default for ClusterAppConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            single_node_mode: true,
            node_id: format!("node-{}", std::process::id()),
            addr: "http://127.0.0.1:18080".to_string(),
            role: "primary".to_string(),
            heartbeat_interval_secs: 10,
            heartbeat_ttl_secs: 60,
        }
    }
}

impl ClusterAppConfig {
    pub fn heartbeat_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.heartbeat_interval_secs)
    }
    pub fn heartbeat_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.heartbeat_ttl_secs)
    }
}

/// E2: 跨节点 RPC 配置（[rpc] 段落）。
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RpcAppConfig {
    /// 本节点 ID；缺省复用 [cluster].node_id
    #[serde(default)]
    pub node_id: Option<String>,
    /// 对端节点 HTTP 端点，例如 ["http://node2:18080", "http://node3:18080"]。
    /// 非空时启用 HttpRpc 出站广播（POST 对端 /api/rpc）。
    #[serde(default)]
    pub peer_endpoints: Vec<String>,
    /// HTTP RPC 超时秒数（默认 5）
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// 节点间共享密钥。非空时，出站请求带 `X-RPC-Secret` 头，
    /// 入站 `/api/rpc` 校验该头；为空则不校验（仅适用于单节点/受信内网）。
    ///
    /// 2026-09-11 新增：此前 `/api/rpc` **完全无鉴权**，任何能访问端口的人
    /// 都可直接调用集群 RPC 方法。
    #[serde(default)]
    pub secret: Option<String>,
}

/// Phase 7.4: audit middleware configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct AuditConfig {
    #[serde(default = "default_audit_enabled")]
    pub enabled: bool,
    #[serde(default = "default_audit_retention_days")]
    pub retention_days: u32,
}

fn default_audit_enabled() -> bool {
    true
}

fn default_audit_retention_days() -> u32 {
    90
}

/// 日志保留策略。
///
/// - **审计日志**（`gb_audit_log`）的保留天数用 `audit.retention_days`（默认 90）；
/// - **系统日志**（`gb_log`）的保留天数在这里（默认 30 天 —— 系统日志量大、
///   排障价值期短）；
/// - 两者都由同一个后台任务按 `cleanup_interval_hours` 清理。
#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    /// 系统日志表 `gb_log` 的保留天数。0 = 不清理。
    #[serde(default = "default_system_log_retention_days")]
    pub system_retention_days: u32,
    /// 清理任务的执行间隔（小时）。0 = 不启动清理任务。
    #[serde(default = "default_log_cleanup_interval_hours")]
    pub cleanup_interval_hours: u64,
}

fn default_system_log_retention_days() -> u32 {
    30
}

fn default_log_cleanup_interval_hours() -> u64 {
    6
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            system_retention_days: default_system_log_retention_days(),
            cleanup_interval_hours: default_log_cleanup_interval_hours(),
        }
    }
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 90,
        }
    }
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod b47_scalar_override_tests {
    use super::*;

    /// compose 的标量覆盖（不要用 `GBSERVER__ZLM__SERVERS__0__*`，那会把节点数组
    /// 解析成 map）：注入的 ZLM 密钥要能覆盖到主节点上；没覆盖时保持仓库配置的值。
    #[test]
    fn scalar_override_applies_the_zlm_secret() {
        std::env::remove_var("GBSERVER_ZLM_PRIMARY_SECRET");
        let cfg = load_config().expect("load config");
        let committed = cfg
            .zlm
            .as_ref()
            .and_then(|zlm| zlm.servers.first())
            .expect("the committed config has a primary node")
            .secret
            .clone();
        std::env::set_var("GBSERVER_ZLM_PRIMARY_SECRET", "rotated-secret");
        let cfg = load_config().expect("load config");
        std::env::remove_var("GBSERVER_ZLM_PRIMARY_SECRET");
        let server = cfg
            .zlm
            .as_ref()
            .and_then(|zlm| zlm.servers.first())
            .expect("the committed config has a primary node");
        assert_eq!(
            server.secret, "rotated-secret",
            "the secret override was ignored"
        );
        // 覆盖是标量替换，不是永久污染：再读一次回到仓库值。
        let cfg = load_config().expect("load config");
        let server = cfg
            .zlm
            .as_ref()
            .and_then(|zlm| zlm.servers.first())
            .unwrap();
        assert_eq!(server.secret, committed);
    }

    /// 提交进仓库的 ZLM 配置模板必须带收紧后的 API 白名单（B47：不再放开到所有
    /// 内网段）。运行期 setServerConfig 改不动这个键（实测 changed:0 且 getServerConfig
    /// 不回），所以它只能随挂载的 config.ini 生效 —— 这里守住文件本身。
    #[test]
    fn the_committed_zlm_config_tightens_the_api_allow_range() {
        let ini = include_str!("../docker/zlm/config.ini");
        let line = ini
            .lines()
            .find(|line| line.starts_with("allow_ip_range="))
            .expect("config.ini declares allow_ip_range");
        assert!(line.contains("127.0.0.1"), "{line}");
        assert!(line.contains("172.16.0.0-172.31.255.255"), "{line}");
        assert!(
            !line.contains("192.168.0.0-192.168.255.255") && !line.contains("10.0.0.0"),
            "the committed default must not open the whole intranet: {line}"
        );
    }
}
