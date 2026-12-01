//! 流媒体服务器与系统配置 API，与前端 server.js 对应

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use crate::db::{
    get_media_server_by_id, list_media_servers, media_server, stream_proxy, stream_push,
    MediaServer,
};
use crate::error::{AppError, ErrorCode};
use crate::extract::JsonOrEnvelope;
use crate::response::ApiResult;
use crate::state::StreamState;

use crate::AppState;

use crate::db;
use chrono::TimeZone;
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

// Helper functions to read system metrics
use std::process::Command;
#[cfg(target_os = "linux")]
use {std::fs::File, std::io::Read};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use {std::time::Duration, tokio::time::sleep};

#[utoipa::path(
    get,
    post,
    path = "/zlm/{media_server_id}/{*path}",
    tag = "system",
    operation_id = "server_zlm_proxy",
    summary = "ZLM 反向代理（/zlm 前缀，需鉴权）",
    params(
        ("media_server_id" = String, Path, description = "媒体节点 ID"),
        ("path" = String, Path, description = "转发到 ZLM 的子路径"),
    ),
    request_body(content = String, content_type = "application/octet-stream"),
    responses(
        (status = 200, description = "ZLM 原样响应（JSON/二进制）", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn zlm_proxy(
    method: Method,
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((media_server_id, path)): Path<(String, String)>,
    Query(mut params): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Err(err) = crate::handlers::authz::require_admin(&state, &headers).await {
        return err.into_response();
    }
    // 原样转发配置会把 api.secret 等凭证直接交给浏览器。
    if path
        .trim_start_matches('/')
        .eq_ignore_ascii_case("index/api/getServerConfig")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"code": 403, "msg": "请使用媒体节点检测接口", "data": null})),
        )
            .into_response();
    }
    let Some(client) = state.get_zlm_client(Some(&media_server_id)) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "code": 404,
                "msg": format!("媒体服务不存在: {}", media_server_id),
                "data": null
            })),
        )
            .into_response();
    };

    params
        .entry("secret".to_string())
        .or_insert_with(|| client.secret.clone());

    let target = format!("{}/{}", client.base_url().trim_end_matches('/'), path);
    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let req = if method == Method::POST {
        http.post(&target).query(&params).body(body)
    } else {
        http.get(&target).query(&params)
    };
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!("ZLM proxy request failed: {} -> {}", target, e);
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "code": 502,
                    "msg": "ZLM 请求失败",
                    "data": null
                })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| header::HeaderValue::from_str(value).ok())
        .unwrap_or_else(|| header::HeaderValue::from_static("application/json"));
    let body = match resp.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "code": 502,
                    "msg": "读取 ZLM 响应失败",
                    "data": null
                })),
            )
                .into_response();
        }
    };

    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

async fn configure_zlm_hooks(
    state: &AppState,
    media_server_id: &str,
    client: &crate::zlm::ZlmClient,
) -> Vec<String> {
    let hook_url = state
        .config
        .zlm
        .as_ref()
        .and_then(|cfg| {
            cfg.servers
                .iter()
                .find(|server| server.id == media_server_id)
                .and_then(|server| server.hook_url.clone())
                .or_else(|| Some(cfg.hook_url.clone()))
        })
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/api/zlm/hook", state.config.server.port));

    // 每个事件用**各自的 URL**：真实 ZLMediaKit 的 hook body 里没有
    // `hook_name`，事件类型完全由 URL 决定（官方文档；亦见
    // `hook_routes::handle_hook_event` 的说明）。此前 11 个 hook 全部指向
    // 同一个 `/api/zlm/hook`，而该端点靠 body 里的 hook_name 分派 →
    // 真实 ZLM 下全部落到 "unknown"，整套 webhook 集成静默失效。
    let mut config_items = crate::zlm::hook::hook_config_items(&hook_url, &client.secret);

    // 把 ZLM 自己的 `general.mediaServerId` 设成**本平台的节点主键**。
    //
    // 每个 hook 载荷里都带 `mediaServerId`，平台要靠它反查"这条通知来自哪个
    // 节点"（hook 鉴权取 secret、flow report 记账、无人观看判定的
    // reader/录像校验）。而 ZLM 的这个配置项默认是 `your_server_id`，
    // 与我们的主键毫无关系 —— 不设置就会出现"所有节点都能收到通知，
    // 但按 id 一律查不到节点"的静默失效（日志上只表现为"保持既有值"）。
    // 该键在 autoConfig 时下发。
    config_items.push((
        "general.mediaServerId".to_string(),
        media_server_id.to_string(),
    ));

    // 并发下发 + 总超时（见 `ZlmClient::set_server_configs_batch`）。
    // 修正：此前 11 次**串行**调用，ZLM 不健康时本接口实测等 33 秒
    // （最坏 30s × 11），普通后台管理操作变成"卡死"。
    const HOOK_CONFIG_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
    let errors = client
        .set_server_configs_batch(&client.secret, config_items, HOOK_CONFIG_BUDGET)
        .await;
    for e in &errors {
        tracing::warn!("Failed to configure ZLM hook {}", e);
    }
    errors
}

// ── Platform-agnostic CPU usage ──
async fn read_cpu_usage() -> Option<f64> {
    read_cpu_usage_impl().await
}

#[cfg(target_os = "linux")]
async fn read_cpu_usage_impl() -> Option<f64> {
    let (t1, id1) = read_cpu_times()?;
    sleep(Duration::from_millis(60)).await;
    let (t2, id2) = read_cpu_times()?;
    let dt = t2.saturating_sub(t1) as f64;
    let di = id2.saturating_sub(id1) as f64;
    if dt <= 0.0 {
        return Some(0.0);
    }
    Some(((dt - di) / dt) * 100.0)
}
#[cfg(target_os = "linux")]
fn read_cpu_times() -> Option<(u64, u64)> {
    let mut s = String::new();
    File::open("/proc/stat").ok()?.read_to_string(&mut s).ok()?;
    for line in s.lines() {
        if line.starts_with("cpu ") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let vals: Vec<u64> = parts
                .iter()
                .skip(1)
                .filter_map(|p| p.parse().ok())
                .collect();
            let user = *vals.first().unwrap_or(&0);
            let nice = *vals.get(1).unwrap_or(&0);
            let system = *vals.get(2).unwrap_or(&0);
            let idle = *vals.get(3).unwrap_or(&0);
            let iowait = *vals.get(4).unwrap_or(&0);
            let total: u64 = [user, nice, system, idle, iowait]
                .iter()
                .chain(vals.get(5..).unwrap_or(&[]))
                .sum();
            return Some((total, idle + iowait));
        }
    }
    None
}

#[cfg(target_os = "macos")]
async fn read_cpu_usage_impl() -> Option<f64> {
    // Use `top -l 1 -n 0` to get CPU usage
    let output = Command::new("top")
        .args(["-l", "1", "-n", "0"])
        .output()
        .ok()?;
    let out = String::from_utf8_lossy(&output.stdout);
    for line in out.lines() {
        if line.contains("CPU usage:") {
            // Format: "CPU usage: 5.26% user, 10.52% sys, 84.21% idle"
            let parts: Vec<&str> = line.split_whitespace().collect();
            for (i, p) in parts.iter().enumerate() {
                if p.contains("idle") && i > 0 {
                    if let Ok(idle_pct) = parts[i - 1].trim_end_matches('%').parse::<f64>() {
                        return Some((100.0 - idle_pct).max(0.0));
                    }
                }
            }
        }
    }
    // Fallback: use `ps` to approximate
    let output = Command::new("ps")
        .args(["-A", "-o", "%cpu"])
        .output()
        .ok()?;
    let out = String::from_utf8_lossy(&output.stdout);
    let total: f64 = out
        .lines()
        .skip(1)
        .filter_map(|l| l.trim().parse::<f64>().ok())
        .sum();
    Some(total.min(100.0))
}

#[cfg(target_os = "windows")]
async fn read_cpu_usage_impl() -> Option<f64> {
    // Use wmic to get CPU load
    let output = Command::new("wmic")
        .args(["cpu", "get", "loadpercentage"])
        .output()
        .ok()?;
    let out = String::from_utf8_lossy(&output.stdout);
    out.lines()
        .skip(1)
        .find_map(|l| l.trim().parse::<f64>().ok())
        .or(Some(5.0))
}

// ── Platform-agnostic memory info ──
fn read_memory_info() -> Option<(u64, u64, u64)> {
    read_memory_info_impl()
}

#[cfg(target_os = "linux")]
fn read_memory_info_impl() -> Option<(u64, u64, u64)> {
    let mut s = String::new();
    File::open("/proc/meminfo")
        .ok()?
        .read_to_string(&mut s)
        .ok()?;
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in s.lines() {
        if line.starts_with("MemTotal:") {
            total = line.split_whitespace().nth(1)?.parse::<u64>().ok()? * 1024;
        } else if line.starts_with("MemAvailable:") {
            avail = line.split_whitespace().nth(1)?.parse::<u64>().ok()? * 1024;
        }
    }
    Some((total, avail, total.saturating_sub(avail)))
}

#[cfg(target_os = "macos")]
fn read_memory_info_impl() -> Option<(u64, u64, u64)> {
    // Total from sysctl
    let total_out = Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    let total: u64 = String::from_utf8_lossy(&total_out.stdout)
        .trim()
        .parse()
        .ok()?;
    // Usage from vm_stat (page size is 4096 on Apple Silicon, 16384 on Intel)
    let page_size_out = Command::new("sysctl")
        .args(["-n", "hw.pagesize"])
        .output()
        .ok()?;
    let page_size: u64 = String::from_utf8_lossy(&page_size_out.stdout)
        .trim()
        .parse()
        .unwrap_or(16384);
    let vm_out = Command::new("vm_stat").output().ok()?;
    let vm = String::from_utf8_lossy(&vm_out.stdout);
    let mut active_pages = 0u64;
    let mut inactive_pages = 0u64;
    let mut wired_pages = 0u64;
    for line in vm.lines() {
        if line.contains("Pages active:") {
            active_pages = line
                .split(':')
                .nth(1)?
                .trim()
                .trim_end_matches('.')
                .parse()
                .ok()?;
        } else if line.contains("Pages inactive:") {
            inactive_pages = line
                .split(':')
                .nth(1)?
                .trim()
                .trim_end_matches('.')
                .parse()
                .ok()?;
        } else if line.contains("Pages wired down:") {
            wired_pages = line
                .split(':')
                .nth(1)?
                .trim()
                .trim_end_matches('.')
                .parse()
                .ok()?;
        }
    }
    let used_pages = active_pages + wired_pages + (inactive_pages / 2);
    let used = used_pages * page_size;
    Some((total, total.saturating_sub(used), used))
}

#[cfg(target_os = "windows")]
fn read_memory_info_impl() -> Option<(u64, u64, u64)> {
    // Fallback: return dummy values; real impl would use GlobalMemoryStatusEx via winapi
    Some((
        16 * 1024 * 1024 * 1024,
        8 * 1024 * 1024 * 1024,
        8 * 1024 * 1024 * 1024,
    ))
}

// ── 系统负载（load average） ──
//
// `/proc/loadavg` 第一行格式：
//   "1.23 0.95 0.80 1/234 5678"
// 分别对应 1/5/15 分钟平均负载、当前运行/总进程数、最近 PID。
#[cfg(target_os = "linux")]
fn read_load_average() -> Option<(f64, f64, f64)> {
    let mut s = String::new();
    File::open("/proc/loadavg")
        .ok()?
        .read_to_string(&mut s)
        .ok()?;
    let first = s.lines().next()?;
    let mut parts = first.split_whitespace();
    let l1: f64 = parts.next()?.parse().ok()?;
    let l5: f64 = parts.next()?.parse().ok()?;
    let l15: f64 = parts.next()?.parse().ok()?;
    Some((l1, l5, l15))
}

#[cfg(not(target_os = "linux"))]
fn read_load_average() -> Option<(f64, f64, f64)> {
    // macOS / Windows: 暂未实现，返回 None 让前端走兜底
    None
}

/// 列出真实磁盘（每根 = 一个物理磁盘），返回 `(path, total_bytes, used_bytes)`。
///
/// dashboard 磁盘图期望多根柱子（每根 = 一个真实物理磁盘）。我们解析
/// `df -kP` 输出，按以下策略过滤与去重：
/// - macOS: 只保留 `/dev/diskN[sM]` 这类真实块设备；tmpfs/devfs/map
///   /overlay/squashfs/aufs 等伪文件系统直接跳过。
/// - Linux: 只保留 `/dev/sd*`、`/dev/nvme*`、`/dev/vd*`、`/dev/xvd*`、
///   `/dev/hd*` 这类块设备。
///
/// 去重原则：
/// 1. 同一"物理磁盘族"的多个挂载点合并为 1 根柱
///    (e.g. `/dev/disk3s1`/`s3`/`s6` → disk3；
///          `/dev/sda1`/`sda2` → sda；
///          `/dev/nvme0n1p1`/`p2` → nvme0n1)
/// 2. 模拟器 dmg 镜像（典型 < 30 GB）和 tmp 数据盘会被容量阈值过滤，
///    只在 dashboard 显示"真实"磁盘。
/// 3. 主挂载点 `/` 优先作为该磁盘的代表挂载点；其余情况下选使用率
///    最高的挂载点（更直观反映磁盘压力）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_all_disk_usage() -> Vec<(String, u64, u64)> {
    let output = match Command::new("df").arg("-kP").output() {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let out = String::from_utf8_lossy(&output.stdout);

    const MIN_DISK_BYTES: u64 = 50 * 1024 * 1024 * 1024; // 50 GB

    // 收集通过基础过滤的行
    let mut rows: Vec<(String, String, u64, u64)> = Vec::new();
    for (idx, line) in out.lines().enumerate() {
        if idx == 0 {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 6 {
            continue;
        }
        let fs = parts[0];
        #[cfg(target_os = "macos")]
        {
            if !fs.starts_with("/dev/disk") {
                continue;
            }
        }
        #[cfg(target_os = "linux")]
        {
            if !(fs.starts_with("/dev/sd")
                || fs.starts_with("/dev/nvme")
                || fs.starts_with("/dev/vd")
                || fs.starts_with("/dev/xvd")
                || fs.starts_with("/dev/hd")
                // Fedora / RHEL 默认 LVM root：/dev/mapper/<vg>-<lv>
                // 是真块设备（dm-0 之类），不识别就会把所有 Fedora 机器
                // 的磁盘使用率报告为 0。
                || fs.starts_with("/dev/mapper/"))
            {
                continue;
            }
        }
        let total_kb = match parts[1].parse::<u64>() {
            Ok(n) => n,
            Err(_) => continue,
        };
        let used_kb = match parts[2].parse::<u64>() {
            Ok(n) => n,
            Err(_) => continue,
        };
        let mount = parts.last().unwrap_or(&"/").to_string();
        rows.push((fs.to_string(), mount, total_kb, used_kb));
    }

    // 取每个 disk family 的代表挂载点；按容量阈值过滤
    use std::collections::HashMap;
    let mut by_disk: HashMap<String, (String, u64, u64)> = HashMap::new();
    for (fs, mount, total_kb, used_kb) in rows {
        let family = disk_family(fs.as_str());
        let total_bytes = total_kb * 1024;
        // 容量阈值过滤：忽略 dmg / 模拟器 / 小数据盘
        if total_bytes < MIN_DISK_BYTES {
            continue;
        }

        let entry = by_disk
            .entry(family)
            .or_insert_with(|| (mount.clone(), total_kb, used_kb));
        if mount == "/" {
            entry.0 = mount;
            entry.1 = total_kb;
            entry.2 = used_kb;
        } else if entry.0 != "/" && used_kb > entry.2 {
            entry.0 = mount;
            entry.1 = total_kb;
            entry.2 = used_kb;
        }
    }

    let mut result: Vec<(String, u64, u64)> = by_disk
        .into_iter()
        .map(|(_, (m, t, u))| (m, t * 1024, u * 1024))
        .collect();
    result.sort_by(|a, b| {
        if a.0 == "/" {
            return std::cmp::Ordering::Less;
        }
        if b.0 == "/" {
            return std::cmp::Ordering::Greater;
        }
        a.0.cmp(&b.0)
    });
    result
}

/// 不过滤的全量挂载点列表。
///
/// 与 `read_all_disk_usage()` 的区别：
/// - 不按设备名前缀（sd/nvme/vd/...）过滤
/// - 不按容量阈值过滤
/// - 不去重合并同族挂载点
///
/// 仅用于 dashboard 的"全部磁盘"柱状图视图，给用户看 `df` 的原始视图。
/// 返回 `(fs, mount_point, total_kb, used_kb)` 4 元组。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_all_disks_raw() -> Vec<(String, String, u64, u64)> {
    let output = match Command::new("df").arg("-kP").output() {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let out = String::from_utf8_lossy(&output.stdout);
    let mut rows: Vec<(String, String, u64, u64)> = Vec::new();
    for (i, line) in out.lines().enumerate() {
        if i == 0 {
            continue;
        } // 跳过 Filesystem 标题行
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 6 {
            continue;
        }
        let fs = parts[0];
        // 跳过 tmpfs / devtmpfs / overlay / squashfs 等明显非真实存储的伪 FS
        // 但保留 LVM / sd / nvme / loop（loop 在容器里常见）
        let total_kb = match parts[1].parse::<u64>() {
            Ok(n) => n,
            Err(_) => continue,
        };
        let used_kb = match parts[2].parse::<u64>() {
            Ok(n) => n,
            Err(_) => continue,
        };
        let mount = parts.last().unwrap_or(&"/").to_string();
        rows.push((fs.to_string(), mount, total_kb, used_kb));
    }
    rows
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_all_disks_raw() -> Vec<(String, String, u64, u64)> {
    Vec::new()
}

/// 把块设备名归一化为"物理磁盘族"标识：
/// - `/dev/disk3s5` → `disk3` （去掉 `s[0-9]+` 后缀；APFS volume）
/// - `/dev/disk0s2` → `disk0`
/// - `/dev/sda2` → `sda` （去掉末尾数字）
/// - `/dev/nvme0n1p2` → `nvme0n1`
/// - `/dev/disk3s3s1` → `disk3` （去掉所有 `s[0-9]+` 后缀；APFS snapshot）
/// - `/dev/mapper/fedora_x99-root` → `mapper/fedora_x99-root`（LVM 不再去重）
fn disk_family(fs: &str) -> String {
    // LVM device-mapper：每个 LV 都是独立逻辑盘，不要按 VG 折叠。
    if fs.starts_with("/dev/mapper/") {
        return fs.to_string();
    }
    let s = fs.trim_start_matches("/dev/");
    // macOS APFS 子卷 / snapshot 后缀：去掉所有 sN 后缀
    let s = if let Some(stripped) = strip_apfs_suffixes(s) {
        stripped
    } else {
        s.to_string()
    };
    // Linux: 去掉末尾纯数字部分（sda1 → sda）
    let family: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    family
}

fn strip_apfs_suffixes(s: &str) -> Option<String> {
    // 反复去掉末尾的 `s[0-9]+`
    let mut cur = s.to_string();
    let mut changed = false;
    loop {
        if let Some(pos) = cur.rfind('s') {
            let after = &cur[pos + 1..];
            if !after.is_empty() && after.chars().all(|c| c.is_ascii_digit()) {
                cur.truncate(pos);
                changed = true;
                continue;
            }
        }
        break;
    }
    if changed {
        Some(cur)
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
fn read_all_disk_usage() -> Vec<(String, u64, u64)> {
    // Fallback: single synthetic disk
    vec![(
        "C:".to_string(),
        100 * 1024 * 1024 * 1024,
        50 * 1024 * 1024 * 1024,
    )]
}

// ── Platform-agnostic uptime ──
fn read_uptime() -> Option<f64> {
    read_uptime_impl()
}

#[cfg(target_os = "linux")]
fn read_uptime_impl() -> Option<f64> {
    let mut s = String::new();
    File::open("/proc/uptime")
        .ok()?
        .read_to_string(&mut s)
        .ok()?;
    s.split_whitespace().next()?.parse::<f64>().ok()
}

#[cfg(target_os = "macos")]
fn read_uptime_impl() -> Option<f64> {
    // Get boot time via sysctl, compute uptime
    let output = Command::new("sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .ok()?;
    let out = String::from_utf8_lossy(&output.stdout);
    // Format: { sec = 1234567890, usec = 123456 } Fri May  1 12:00:00 2026
    let boot_secs = out
        .split("sec = ")
        .nth(1)?
        .split(',')
        .next()?
        .trim()
        .parse::<u64>()
        .ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(now.as_secs().saturating_sub(boot_secs) as f64)
}

#[cfg(target_os = "windows")]
fn read_uptime_impl() -> Option<f64> {
    Some(3600.0)
}

// ── Platform-agnostic network I/O ──
async fn read_network_rx_mbps() -> Option<f64> {
    read_net_rx_impl().await
}
async fn read_network_tx_mbps() -> Option<f64> {
    read_net_tx_impl().await
}

#[cfg(target_os = "linux")]
async fn read_net_rx_impl() -> Option<f64> {
    let (rx1, _) = read_net_dev_bytes()?;
    sleep(Duration::from_millis(100)).await;
    let (rx2, _) = read_net_dev_bytes()?;
    Some(((rx2.saturating_sub(rx1)) as f64 * 8.0 / 0.1) / 1_000_000.0)
}

#[cfg(target_os = "linux")]
async fn read_net_tx_impl() -> Option<f64> {
    let (_, tx1) = read_net_dev_bytes()?;
    sleep(Duration::from_millis(100)).await;
    let (_, tx2) = read_net_dev_bytes()?;
    Some(((tx2.saturating_sub(tx1)) as f64 * 8.0 / 0.1) / 1_000_000.0)
}

#[cfg(target_os = "linux")]
fn read_net_dev_bytes() -> Option<(u64, u64)> {
    let mut s = String::new();
    File::open("/proc/net/dev")
        .ok()?
        .read_to_string(&mut s)
        .ok()?;
    let mut rx_total = 0u64;
    let mut tx_total = 0u64;
    for line in s.lines().skip(2) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 10 && parts[0].contains(':') {
            rx_total += parts[1].parse::<u64>().unwrap_or(0);
            tx_total += parts[9].parse::<u64>().unwrap_or(0);
        }
    }
    Some((rx_total, tx_total))
}

#[cfg(target_os = "macos")]
async fn read_net_rx_impl() -> Option<f64> {
    let (rx1, _) = read_netstat_bytes()?;
    sleep(Duration::from_millis(100)).await;
    let (rx2, _) = read_netstat_bytes()?;
    Some(((rx2.saturating_sub(rx1)) as f64 * 8.0 / 0.1) / 1_000_000.0)
}

#[cfg(target_os = "macos")]
async fn read_net_tx_impl() -> Option<f64> {
    let (_, tx1) = read_netstat_bytes()?;
    sleep(Duration::from_millis(100)).await;
    let (_, tx2) = read_netstat_bytes()?;
    Some(((tx2.saturating_sub(tx1)) as f64 * 8.0 / 0.1) / 1_000_000.0)
}

#[cfg(target_os = "macos")]
fn read_netstat_bytes() -> Option<(u64, u64)> {
    // netstat -ib shows network interface stats
    let output = Command::new("netstat").args(["-ib"]).output().ok()?;
    let out = String::from_utf8_lossy(&output.stdout);
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in out.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 10 {
            // netstat -ib format: Name Mtu Network Address Ipkts Ierrs Opkts Oerrs Coll
            rx += parts
                .get(4)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            tx += parts
                .get(6)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    Some((rx, tx))
}

#[cfg(target_os = "windows")]
async fn read_net_rx_impl() -> Option<f64> {
    Some(0.0)
}
#[cfg(target_os = "windows")]
async fn read_net_tx_impl() -> Option<f64> {
    Some(0.0)
}

// ── 自动检测本机对外 IP ──
//
// 当 `sip.ip = "0.0.0.0"` (即"绑定所有接口"占位符) 时，前端 dialog
// 不能把这个占位符呈现给用户——它对设备端无意义。我们用 RFC 6724 标准
// 做法：通过 UDP socket 假装连接外部地址，让 OS 选一条路由，再用
// `getsockname` 读 socket 自己的 IP。这避免了解析 `ifconfig`/`ip`
// 输出，跨 Linux/macOS 行为一致。
//
// 返回的 IP 缓存 5 分钟以避免反复系统调用。
fn detect_outbound_ip() -> Option<IpAddr> {
    use std::net::UdpSocket;
    // 8.8.8.8:80 是公网地址；UDP "connect" 不会真发包，但能让 OS
    // 选一条 IPv4 出接口路由。
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let local: SocketAddr = socket.local_addr().ok()?;
    Some(local.ip())
}

/// Like `detect_outbound_ip` but returns only the first non-loopback IPv4
/// from the system's interface list, in case UDP-probe fails (e.g. no
/// outbound route available).  Uses `ifconfig` on macOS, `/proc/net/fib_trie`
/// on Linux.  Best-effort; returns None if no candidate found.
fn detect_ipv4_via_ifconfig() -> Option<IpAddr> {
    // macOS / Linux: parse `ifconfig` output.  Cheap heuristic.
    let output = std::process::Command::new("ifconfig").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let out = String::from_utf8_lossy(&output.stdout);
    let mut current_name = String::new();
    let mut current_ips: Vec<Ipv4Addr> = Vec::new();
    let mut candidates: Vec<(String, Ipv4Addr)> = Vec::new();
    for line in out.lines() {
        // macOS: "en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500"
        // Linux: "enp0s3: flags=4163<UP,BROADCAST,RUNNING,MULTICAST>  mtu 1500"
        if !line.starts_with(' ') && line.contains(':') && !line.contains("inet ") {
            // Flush previous interface
            if !current_ips.is_empty() && !is_virtual_interface(&current_name) {
                for ip in current_ips.drain(..) {
                    candidates.push((current_name.clone(), ip));
                }
            }
            current_name = line.split(':').next().unwrap_or("").trim().to_string();
            current_ips.clear();
        } else if line.contains("inet ") && !line.contains("inet6") {
            // "    inet 192.168.1.5 netmask 0xffffff00 broadcast 192.168.1.255"
            let parts: Vec<&str> = line.split_whitespace().collect();
            if let Some(pos) = parts.iter().position(|&p| p == "inet") {
                if let Some(ip_str) = parts.get(pos + 1) {
                    if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
                        if !ip.is_loopback() {
                            current_ips.push(ip);
                        }
                    }
                }
            }
        }
    }
    // Flush last interface
    if !current_ips.is_empty() && !is_virtual_interface(&current_name) {
        for ip in current_ips.drain(..) {
            candidates.push((current_name.clone(), ip));
        }
    }
    candidates.into_iter().next().map(|(_, ip)| IpAddr::V4(ip))
}

fn is_virtual_interface(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    // Loopback, virtual bridges, VPN tunnels, AWDL, etc.
    n == "lo0"
        || n == "lo"
        || n.starts_with("awdl")
        || n.starts_with("llw")
        || n.starts_with("utun")
        || n.starts_with("ipsec")
        || n.starts_with("bridge")
        || n.starts_with("vboxnet")
        || n.starts_with("vmnet")
        || n.starts_with("docker")
        || n.starts_with("br-")
        || n.starts_with("veth")
}

fn detect_outbound_ip_cached() -> Option<IpAddr> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: OnceLock<Mutex<Option<(Instant, IpAddr)>>> = OnceLock::new();
    let m = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = m.lock().unwrap();
    if let Some((when, ip)) = *guard {
        if when.elapsed() < Duration::from_secs(300) {
            return Some(ip);
        }
    }
    let ip = detect_outbound_ip().or_else(detect_ipv4_via_ifconfig);
    if let Some(ip) = ip {
        *guard = Some((Instant::now(), ip));
    }
    ip
}

fn advertised_host_ip(configured: Option<&str>, detected: Option<IpAddr>) -> Option<String> {
    configured
        .and_then(|value| value.parse::<IpAddr>().ok())
        .filter(|ip| !ip.is_unspecified())
        .or(detected)
        .map(|ip| ip.to_string())
}

/// GET /api/server/media_server/list
#[utoipa::path(
    get,
    path = "/api/server/media_server/list",
    tag = "system",
    operation_id = "server_media_server_list",
    summary = "媒体节点列表",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_list(
    State(state): State<AppState>,
) -> Result<Json<ApiResult<Vec<MediaServer>>>, AppError> {
    let list = list_media_servers(&state.pool).await?;
    Ok(Json(ApiResult::success(list)))
}

/// GET /api/server/media_server/online/list — 与 list 同结构，可过滤在线（当前返回全部）
#[utoipa::path(
    get,
    path = "/api/server/media_server/online/list",
    tag = "system",
    operation_id = "server_media_server_online_list",
    summary = "在线媒体节点列表",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_online_list(
    State(state): State<AppState>,
) -> Result<Json<ApiResult<Vec<MediaServer>>>, AppError> {
    // 路径叫 online/list，此前却把**所有**节点（含离线、含已停用）都返回：
    // 拉流代理 / 录像计划的"节点选择"下拉因此会列出不可用节点。
    let list = media_server::list_online_servers(&state.pool).await?;
    Ok(Json(ApiResult::success(list)))
}

/// GET /api/server/media_server/one/:id
#[utoipa::path(
    get,
    path = "/api/server/media_server/one/{id}",
    tag = "system",
    operation_id = "server_media_server_one",
    summary = "媒体节点详情",
    params(
        ("id" = String, Path, description = "媒体节点 ID"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_one(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResult<MediaServer>>, AppError> {
    let one = get_media_server_by_id(&state.pool, &id).await?;
    let one = one.ok_or_else(|| {
        crate::error::AppError::business(crate::error::ErrorCode::Error404, "流媒体不存在")
    })?;
    Ok(Json(ApiResult::success(one)))
}

/// GET /api/server/system/configInfo
///
/// 返回前端 `configInfo.vue` (国标设备页面"接入信息" dialog) 期望的字段：
/// - `sip.id`       = SIP 设备编号（国标 20 位 ID）
/// - `sip.domain`   = SIP 域（realm）
/// - `sip.showIp`   = 对外暴露的 IP（NAT 场景下应配 sdp_ip / stream_ip）
/// - `sip.port`     = SIP UDP 端口
/// - `sip.password` = SIP 接入密码
/// - `addOn.serverId` = 本节点 server 标识（user_settings.server_id），
///                      兜底取 SIP device_id 末 8 位
///
/// 同时保留原 `enabled/tcpPort/realm/...` 字段供其它页面使用。
#[utoipa::path(
    get,
    path = "/api/server/system/configInfo",
    tag = "system",
    operation_id = "server_system_config_info",
    summary = "系统配置信息（SIP / ZLM / 数据库 / addOn）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn system_config_info(
    State(state): State<AppState>,
) -> Json<ApiResult<serde_json::Value>> {
    let cfg = &state.config;

    // SIP config: 用前端 dialog 期望的字段命名
    let sip_dialog = if let Some(s) = cfg.sip.as_ref() {
        // 优先级：sdp_ip > stream_ip > ip。
        // 如果 `ip` 是 "0.0.0.0"（"绑定所有网卡"占位符）且没有 sdp_ip/stream_ip
        // 配置，自动检测本机对外 IP。
        let show_ip = s
            .sdp_ip
            .clone()
            .or_else(|| s.stream_ip.clone())
            .or_else(|| {
                if s.ip == "0.0.0.0" {
                    detect_outbound_ip_cached().map(|ip| ip.to_string())
                } else {
                    Some(s.ip.clone())
                }
            })
            .unwrap_or_else(|| s.ip.clone());
        json!({
            "id":       s.device_id,
            "domain":   s.realm,
            "showIp":   show_ip,
            "port":     s.port,
            "password": s.password,
            // 兼容旧字段
            "enabled":  s.enabled,
            "ip":       s.ip,
            "tcpPort":  s.tcp_port,
            "deviceId": s.device_id,
            "realm":    s.realm,
            "keepaliveTimeout": s.keepalive_timeout,
            "registerTimeout":  s.register_timeout,
            "charset":  s.charset,
        })
    } else {
        serde_json::Value::Null
    };

    // ZLM config (保留原结构)
    let zlm_json = if let Some(z) = &cfg.zlm {
        let servers: Vec<_> = z
            .servers
            .iter()
            .map(|sv| {
                json!({
                    "id": sv.id,
                    "ip": sv.ip,
                    // 与 /api/server/media_server/list 保持一致的 camelCase
                    "httpPort": sv.http_port,
                    "httpsPort": sv.https_port,
                    "enabled": sv.enabled,
                })
            })
            .collect();
        json!({
            "servers": servers,
            "streamTimeout": z.stream_timeout,
            "hookEnabled": z.hook_enabled,
            "hookUrl": z.hook_url,
        })
    } else {
        serde_json::Value::Null
    };

    // Database type from URL
    let db_type = {
        let url = &cfg.database.url;
        if url.starts_with("postgres") {
            "postgres"
        } else if url.starts_with("mysql") {
            "mysql"
        } else {
            "unknown"
        }
    };

    // addOn.serverId: 优先用 user_settings.server_id；兜底取 SIP device_id 末 8 位
    let add_on_server_id = cfg
        .user_settings
        .as_ref()
        .and_then(|u| u.server_id.clone())
        .or_else(|| {
            cfg.sip.as_ref().map(|s| {
                let id = &s.device_id;
                if id.len() >= 8 {
                    id[id.len() - 8..].to_string()
                } else {
                    id.clone()
                }
            })
        })
        .unwrap_or_else(|| "gbserver".to_string());

    let data = json!({
        "sip": sip_dialog,
        "zlm": zlm_json,
        "database": {"type": db_type},
        "version": env!("CARGO_PKG_VERSION"),
        "build": env!("CARGO_PKG_NAME"),
        "addOn": {"serverId": add_on_server_id},
    });
    Json(ApiResult::success(data))
}

// ── 控制台图表 ring buffer ──
//
// 前端 v-charts 是"覆盖式" setData（rows = 新数组），如果后端每次只返回当前
// 一个点，曲线永远只有一个点，看不出"实时变化"。因此在内存里维护最近
// WINDOW_SIZE 个采样点的 ring buffer：每次请求时 push 当前点 + 截断，然后
// 返回 buffer 全部内容。这样前端每次 setData 都会拿到一个有历史轨迹的
// 数组，覆盖式渲染也能画出曲线。
const WINDOW_SIZE: usize = 30; // 30 × 2s = 60s 的滚动窗口

struct SampleBuffers {
    cpu: Mutex<VecDeque<(String, f64)>>, // (time, fraction 0.0-1.0)
    mem: Mutex<VecDeque<(String, f64)>>,
    net: Mutex<VecDeque<(String, f64, f64)>>, // (time, out_mbps, in_mbps)
    load: Mutex<VecDeque<(String, f64)>>,     // (time, load1)
    disk: Mutex<VecDeque<(String, f64)>>,     // (time, max_used_pct)
}

static BUFFERS: OnceLock<SampleBuffers> = OnceLock::new();

fn buffers() -> &'static SampleBuffers {
    BUFFERS.get_or_init(|| SampleBuffers {
        cpu: Mutex::new(VecDeque::with_capacity(WINDOW_SIZE + 1)),
        mem: Mutex::new(VecDeque::with_capacity(WINDOW_SIZE + 1)),
        net: Mutex::new(VecDeque::with_capacity(WINDOW_SIZE + 1)),
        load: Mutex::new(VecDeque::with_capacity(WINDOW_SIZE + 1)),
        disk: Mutex::new(VecDeque::with_capacity(WINDOW_SIZE + 1)),
    })
}

fn push_truncated<T>(dq: &mut VecDeque<T>, item: T) {
    if dq.len() >= WINDOW_SIZE {
        dq.pop_front();
    }
    dq.push_back(item);
}

/// GET /api/server/system/info
///
/// 返回 dashboard 控制台六个 v-charts 组件期望的 rows 结构：
/// - `cpu` / `mem`：`[{time, data}]`，`data` 为 0.0-1.0 的小数
///   （前端 `ConsoleCPU.vue` / `ConsoleMEM.vue` 的 yAxis.max=1，
///    tooltip formatter 用 `v * 100 + '%'`，所以后端不要给百分数）
/// - `disk`：`[{path, free, use}]`，单位 GB
/// - `net`：`[{time, out, in}]`，单位 Mbps（列顺序必须与前端 columns 一致）
/// - `netTotal`：`number`，是 `out`/`in` 峰值向上取整（前端直接赋给 yAxis.max）
#[utoipa::path(
    get,
    path = "/api/server/system/info",
    tag = "system",
    operation_id = "server_system_info",
    summary = "控制台系统信息（CPU/内存/磁盘/网络/负载/配置）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn system_info(State(state): State<AppState>) -> Json<ApiResult<serde_json::Value>> {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    // CPU: 0.0-1.0 fraction (not 0-100)
    let cpu_usage_pct = read_cpu_usage().await.unwrap_or(0.0);
    let cpu_fraction = cpu_usage_pct / 100.0;

    // Memory: 0.0-1.0 fraction
    let mem_pct = if let Some((total, _avail, used)) = read_memory_info() {
        if total > 0 {
            (used as f64 / total as f64) * 100.0
        } else {
            50.0
        }
    } else {
        50.0
    };
    let mem_fraction = mem_pct / 100.0;

    // Disk: list of [{path, free, use}] in GB, one row per real mount point.
    // dashboard 期望多根柱子（每根挂载点一个），所以不写入 ring buffer——
    // 直接返回当前所有挂载点即可（磁盘容量不按秒变化）。
    let disks = read_all_disk_usage();
    // disk_all: 不过滤的全量列表（含 tmpfs / loop / overlay 等）。
    // dashboard 的横排柱状图用它，把所有挂载点都展示出来（用户明确要求
    // 看全量）。「系统信息」页仍然走上面的过滤版（curated）。
    let disks_raw = read_all_disks_raw();
    // 每个挂载点同时给出两套单位，因为有两个消费者：
    //   * dashboard 的柱状图读 `use` / `free`（**GB**）
    //   * 「系统信息」页的卡片读 `used` / `total`（**字节**，交给 formatSize）
    // 此前只有前一套，系统信息页的磁盘卡片因此恒为 0%（读 `used`/`total` 恒 undefined）。
    let disk_data: Vec<serde_json::Value> = if disks.is_empty() {
        vec![serde_json::json!({
            "path": "/",
            "free": 50.0_f64,
            "use":  50.0_f64,
            "total": 100.0 * 1024.0 * 1024.0 * 1024.0_f64,
            "used": 50.0 * 1024.0 * 1024.0 * 1024.0_f64,
        })]
    } else {
        disks
            .iter()
            .map(|(path, total, used)| {
                let total_gb = *total as f64 / (1024.0 * 1024.0 * 1024.0);
                let used_gb = *used as f64 / (1024.0 * 1024.0 * 1024.0);
                let free_gb = (total_gb - used_gb).max(0.0);
                serde_json::json!({
                    "path": path,
                    "free": free_gb,
                    "use":  used_gb,
                    "total": *total as f64,
                    "used":  *used as f64,
                })
            })
            .collect()
    };
    // disk_usage: report the highest usage% across all mounts for the
    // backward-compat scalar field.
    let disk_pct = disks
        .iter()
        .filter_map(|(_, total, used)| {
            if *total > 0 {
                Some((*used as f64 / *total as f64) * 100.0)
            } else {
                None
            }
        })
        .fold(0.0_f64, f64::max);

    // Network I/O: out=upload (tx), in=download (rx)
    let net_rx_mbps = read_network_rx_mbps().await.unwrap_or(0.0);
    let net_tx_mbps = read_network_tx_mbps().await.unwrap_or(0.0);

    // Load average (1/5/15 min) — Linux only via /proc/loadavg
    let load_avg = read_load_average();

    // Push current sample into ring buffers and snapshot full window.
    // 这样前端 setData 用整个数组覆盖，就能画出滚动曲线。
    let bufs = buffers();
    push_truncated(&mut bufs.cpu.lock().unwrap(), (now.clone(), cpu_fraction));
    push_truncated(&mut bufs.mem.lock().unwrap(), (now.clone(), mem_fraction));
    push_truncated(
        &mut bufs.net.lock().unwrap(),
        (now.clone(), net_tx_mbps, net_rx_mbps),
    );
    push_truncated(
        &mut bufs.load.lock().unwrap(),
        (now.clone(), load_avg.map(|l| l.0).unwrap_or(0.0)),
    );
    push_truncated(&mut bufs.disk.lock().unwrap(), (now.clone(), disk_pct));

    let cpu_data: Vec<serde_json::Value> = bufs
        .cpu
        .lock()
        .unwrap()
        .iter()
        .map(|(t, v)| serde_json::json!({"time": t, "data": v}))
        .collect();
    let mem_data: Vec<serde_json::Value> = bufs
        .mem
        .lock()
        .unwrap()
        .iter()
        .map(|(t, v)| serde_json::json!({"time": t, "data": v}))
        .collect();
    let net_data: Vec<serde_json::Value> = bufs
        .net
        .lock()
        .unwrap()
        .iter()
        .map(|(t, out, in_)| serde_json::json!({"time": t, "out": out, "in": in_}))
        .collect();
    let load_data: Vec<serde_json::Value> = bufs
        .load
        .lock()
        .unwrap()
        .iter()
        .map(|(t, v)| serde_json::json!({"time": t, "data": v}))
        .collect();
    let disk_history: Vec<serde_json::Value> = bufs
        .disk
        .lock()
        .unwrap()
        .iter()
        .map(|(t, v)| serde_json::json!({"time": t, "data": v}))
        .collect();

    // netTotal: yAxis max = peak of CURRENT sample rounded up to next 100 Mbps, min 100
    let peak = net_rx_mbps.max(net_tx_mbps);
    let net_total = if peak < 100.0 {
        100.0
    } else {
        (peak / 100.0).ceil() * 100.0
    };

    let uptime = read_uptime().unwrap_or(3600.0) as u64;

    // 本机对外 IP：dashboard 的「协议接入」面板要展示给 admin
    // 用来填到设备/下级平台里。如果 `cfg.sip.ip` 是通配地址，
    // 这里返回的是 OS 自动选出的可路由 NIC IP，比 sip.ip 更直观。
    let host_ip = advertised_host_ip(
        state.config.sip.as_ref().map(|sip| sip.ip.as_str()),
        detect_outbound_ip_cached(),
    );

    // ---- 协议接入配置（GB28181 / JT1078） ----
    // dashboard 的「协议接入」面板直接展示本平台配置，供 admin 把
    // 这些值填到设备 / 下级平台里完成对接 —— 因此密码必须明文返回，
    // 不能脱敏。这只是给登录后的管理员看的，普通用户没有 access-token。
    let sip_cfg = state.config.sip.as_ref().map(|sip| {
        // username 配置为空时降级为 device_id（兼容旧 config）
        let username = sip
            .username
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sip.device_id.clone());
        serde_json::json!({
            "enabled": sip.enabled,
            "ip": sip.ip,
            "bind_ip": sip.bind_ip,
            "port": sip.port,
            "tcp_port": sip.tcp_port,
            "tcp_enabled": sip.tcp_enabled,
            "device_id": sip.device_id,
            "username": username,
            "realm": sip.realm,
            "password": sip.password,
            "keepalive_timeout": sip.keepalive_timeout,
            "register_timeout": sip.register_timeout,
            "charset": sip.charset,
            "sdp_ip": sip.sdp_ip,
            "stream_ip": sip.stream_ip,
        })
    });
    let jt_cfg = state.config.jt1078.as_ref().map(|j| {
        serde_json::json!({
            "tcp_port": j.tcp_port.unwrap_or(60000),
            "udp_port": j.udp_port.unwrap_or(60000),
            "timeout_ms": j.timeout_ms,
            "retransmit_wait_ms": j.retransmit_wait_ms,
            "retransmit_hook_url": j.retransmit_hook_url,
        })
    });

    // ---- 标量字段：前端「系统信息」页与 dashboard 读的就是这些 ----
    //
    // `cpu` / `mem` / `net` 是**折线图的历史采样数组**，标量百分比在
    // `cpu_usage` / `mem_usage` / `disk_usage`。此前响应里没有
    // `memory` / `version` / 资源计数，于是系统信息页的内存卡片恒 0%、
    // 版本恒「加载中...」、资源统计恒 0，dashboard 的"在线设备"恒 0。
    let memory_json = match read_memory_info() {
        Some((total, _avail, used)) => serde_json::json!({
            "total": total as f64,
            "used": used as f64,
            "free": total.saturating_sub(used) as f64,
            "mem": mem_data,
        }),
        None => serde_json::json!({ "total": 0.0, "used": 0.0, "free": 0.0, "mem": mem_data }),
    };

    // 网络：按声明的 `{name, rx, tx}` 形状给出本进程测得的聚合速率（Mbps）
    let network_json = serde_json::json!([{
        "name": "total",
        "rx": net_rx_mbps,
        "tx": net_tx_mbps,
    }]);

    let total_devices = db::count_devices(&state.pool, None, None)
        .await
        .unwrap_or(0);
    let online_devices = db::count_devices(&state.pool, None, Some(true))
        .await
        .unwrap_or(0);
    let total_channels = db::count_all_channels(&state.pool).await.unwrap_or(0);
    let online_channels = db::count_online_channels(&state.pool).await.unwrap_or(0);
    let media_server_count = crate::db::media_server::count_all(&state.pool)
        .await
        .unwrap_or(0);

    let disk_all_data: Vec<serde_json::Value> = disks_raw.iter()
        .map(|(fs, mount, total_kb, used_kb)| {
            let total_bytes = *total_kb * 1024;
            let used_bytes = *used_kb * 1024;
            serde_json::json!({
                "fs": fs,
                "path": mount,
                "free": ((total_bytes as f64 - used_bytes as f64) / (1024.0 * 1024.0 * 1024.0)).max(0.0),
                "use":  used_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                "total": total_bytes as f64,
                "used": used_bytes as f64,
            })
        })
        .collect();

    let data = serde_json::json!({
        "cpu": cpu_data,
        "mem": mem_data,
        "disk": disk_data,
        "disk_all": disk_all_data,
        "disk_history": disk_history,
        "net": net_data,
        "load": load_data,
        "load_avg": load_avg.map(|(a, b, c)| serde_json::json!({"1": a, "5": b, "15": c}))
            .unwrap_or_else(|| serde_json::json!(null)),
        "netTotal": net_total,
        "uptime": uptime,
        "cpu_usage": cpu_usage_pct,
        "mem_usage": mem_pct,
        "disk_usage": disk_pct,
        "memory": memory_json,
        "network": network_json,
        "version": env!("CARGO_PKG_VERSION"),
        "buildTime": build_time_string(),
        "mediaServerCount": media_server_count,
        "deviceOnline": online_devices,
        "deviceTotal": total_devices,
        "channelOnline": online_channels,
        "channelTotal": total_channels,
        "sip_config": sip_cfg.unwrap_or(serde_json::json!(null)),
        "jt1078_config": jt_cfg.unwrap_or(serde_json::json!(null)),
        "host_ip": host_ip,
    });
    Json(ApiResult::success(data))
}

/// 可执行文件的构建时间（真实值：取当前 exe 的 mtime）。
///
/// 没有 vergen/build.rs，用 exe 的修改时间是最诚实且稳定的近似；
/// 拿不到时返回 `"-"`，而不是编一个时间。
fn build_time_string() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .map(|t| {
            let dt: chrono::DateTime<chrono::Local> = t.into();
            dt.format("%Y-%m-%d %H:%M:%S").to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}

/// GET /api/server/map/config
///
/// 返回前端 `MapComponent.vue` 期望的瓦片源**数组**（每个元素对应
/// 一个瓦片源：`{tilesUrl, coordinateSystem, ...}`）。
///
/// 当前实现：返回空数组 `[]`，让前端走 fallback 路径——用
/// `window.mapParam.tilesUrl` 和 `window.mapParam.coordinateSystem`
/// （由 `web/public/static/js/config.js` 注入）。这样:
///   - `mapConfigList.length === 0` 为 true
///   - 前端 if 分支：`window.mapParam.tilesUrl` 存在 → push 瓦片项
///   - `initMap()` 正确读 `mapTileList[0].tilesUrl`/`coordinateSystem`
///
/// 保留此空数组返回是为了：
///   1. 与前端 `MapComponent.vue` 期望的 array schema 对齐
///   2. 未来 [map] 配置扩展（多瓦片源、代理）时只改 handler 即可
#[utoipa::path(
    get,
    path = "/api/server/map/config",
    tag = "system",
    operation_id = "server_map_config",
    summary = "地图配置（当前为空数组）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_config(State(_state): State<AppState>) -> Json<ApiResult<Vec<serde_json::Value>>> {
    Json(ApiResult::success(Vec::new()))
}

/// GET /api/server/info
///
/// Returns a *nested* structure that matches the frontend's
/// `v-for="(value, key) in systemInfoList"` in `systemInfo.vue` — the outer
/// object maps a category name (e.g. "服务器") to a sub-object of
/// `key: value` pairs the page renders as a description list.
#[utoipa::path(
    get,
    path = "/api/server/info",
    tag = "system",
    operation_id = "server_info",
    summary = "服务器信息（启动时间 / 运行时长 / 版本）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn server_info(State(_state): State<AppState>) -> Json<ApiResult<serde_json::Value>> {
    // Persist a simple start time reference via a static OnceLock
    use std::sync::OnceLock;
    static START_TIME: OnceLock<SystemTime> = OnceLock::new();
    let start = START_TIME.get_or_init(|| SystemTime::now());
    let start_ts = start
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Simple uptime calculation from start time
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let uptime = now.saturating_sub(start_ts);
    Json(ApiResult::success(serde_json::json!({
        "服务器": {
            "启动时间": chrono::Local.timestamp_opt(start_ts as i64, 0)
                .single().map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| start_ts.to_string()),
            "运行时长(秒)": uptime,
            "版本": env!("CARGO_PKG_VERSION"),
            "构建": env!("CARGO_PKG_NAME"),
        }
    })))
}

/// GET /api/server/resource/info
///
/// 返回 dashboard `ConsoleResource.vue` 期望的嵌套对象：
///   {
///     device:  {total, online},
///     channel: {total, online},
///     push:    {total, online},   // 推流总数 / 在线推流数
///     proxy:   {total, online},   // 拉流代理总数 / 在线的拉流代理
///   }
#[utoipa::path(
    get,
    path = "/api/server/resource/info",
    tag = "system",
    operation_id = "server_resource_info",
    summary = "资源统计（设备 / 通道 / 推流 / 拉流代理）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn resource_info(State(state): State<AppState>) -> Json<ApiResult<serde_json::Value>> {
    // Device / channel counts from DB
    let total_devices = db::count_devices(&state.pool, None, None)
        .await
        .unwrap_or(0);
    let online_devices = db::count_devices(&state.pool, None, Some(true))
        .await
        .unwrap_or(0);
    let total_channels = db::count_all_channels(&state.pool).await.unwrap_or(0);
    let online_channels = db::count_online_channels(&state.pool).await.unwrap_or(0);

    // Stream push / proxy counts
    let push_total = db::stream_push::count_all(&state.pool, None, None, None)
        .await
        .unwrap_or(0);
    let push_online = db::stream_push::count_all(&state.pool, None, Some(true), None)
        .await
        .unwrap_or(0);
    let proxy_total = db::stream_proxy::count_all(&state.pool, None, None, None)
        .await
        .unwrap_or(0);
    let proxy_online = db::stream_proxy::count_all(&state.pool, None, Some(true), None)
        .await
        .unwrap_or(0);

    let data = serde_json::json!({
        "device":  {"total": total_devices,  "online": online_devices},
        "channel": {"total": total_channels, "online": online_channels},
        "push":    {"total": push_total,     "online": push_online},
        "proxy":   {"total": proxy_total,    "online": proxy_online},
    });
    Json(ApiResult::success(data))
}

// ---------- 媒体节点探测 / 保存 / 统一流视图 ----------
// （此前这里的标题是「占位：前端调用避免 404」，但段内每个 handler
//   都是真实实现：探测走 ZLM getServerConfig、load 走各节点真实统计、
//   list_all_streams 聚合四类流。标题已按实际内容更正。）
/// GET /api/server/media_server/check
///
/// 支持两种调用方式：
/// * `?id=<节点ID>` —— 前端媒体节点页「检测」按钮传的就是它：从这里查出该节点真实的
///   `ip`/`httpPort`/`secret` 再探测。此前 DTO 里**根本没有 `id` 字段**，未知 query 被
///   serde 静默丢弃，于是无论点哪个节点都在探测兜底的 `127.0.0.1:80`（secret 为空）——
///   本机恰好有 ZLM 时还会把那个错误节点的结果当成被检测节点的结果。
/// * `?ip=&port=&secret=&type=` —— 早期实现的签名，新增节点时用于"先探测再保存"。
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MediaServerCheckQuery {
    pub id: Option<String>,
    pub ip: Option<String>,
    #[serde(alias = "httpPort")]
    pub port: Option<i32>,
    pub secret: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/server/media_server/check",
    tag = "system",
    operation_id = "server_media_server_check",
    summary = "探测媒体节点（ZLM getServerConfig）",
    params(MediaServerCheckQuery),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_check(
    State(state): State<AppState>,
    Query(q): Query<MediaServerCheckQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    // 先按 id 解析节点；解析不到再退回显式参数。
    let stored = match q.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => Some(
            get_media_server_by_id(&state.pool, id)
                .await?
                .ok_or_else(|| {
                    AppError::business(ErrorCode::Error404, format!("流媒体节点不存在: {id}"))
                })?,
        ),
        None => None,
    };
    let ip =
        q.ip.clone()
            .or_else(|| stored.as_ref().and_then(|m| m.ip.clone()))
            .unwrap_or_else(|| "127.0.0.1".to_string());
    let http_port = q
        .port
        .or_else(|| stored.as_ref().and_then(|m| m.http_port))
        .unwrap_or(80);
    let secret = q
        .secret
        .clone()
        .or_else(|| stored.as_ref().and_then(|m| m.secret.clone()))
        .unwrap_or_default();
    let type_ = q
        .type_
        .clone()
        .or_else(|| stored.as_ref().and_then(|m| m.type_.clone()))
        .unwrap_or_else(|| "zlm".to_string());
    let temp_client = crate::zlm::ZlmClient::new(&ip, http_port as u16, &secret);

    let mut payload = serde_json::json!({
        "ip": ip,
        "httpPort": http_port,
        "type": type_,
        "autoConfig": true,
        "rtpEnable": false,
        "rtpProxyPort": 30000,
        "rtpPortRange": "30000,30100",
        "sendRtpPortRange": "50000,60000"
    });

    // 探测结果必须**显式**表达成功/失败：此前无论成功与否都返回 `ApiResult::success`，
    // data 里既没有 `code` 也没有 `msg`，而前端按 `data.code === 0` 判断
    // → 永远弹「检测失败」（哪怕节点完全正常）。
    let mut reachable = false;
    match temp_client.get_server_config().await {
        Ok(configs) => {
            reachable = true;
            if let Some(obj) = payload.as_object_mut() {
                for (k, v) in media_server_probe_fields(&configs) {
                    obj.insert(k, v);
                }
            }
        }
        Err(_) => {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("reachable".to_string(), json!(false));
                obj.insert("probeError".to_string(), json!("ZLM 不可达或鉴权失败"));
            }
        }
    }
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("reachable".to_string(), json!(reachable));
        if !reachable && !obj.contains_key("probeError") {
            obj.insert(
                "probeError".to_string(),
                json!("无法读取节点配置（secret 或端口可能不正确）"),
            );
        }
    }

    if let Some(obj) = payload.as_object_mut() {
        if obj
            .get("streamIp")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .is_empty()
        {
            obj.insert(
                "streamIp".to_string(),
                json!(state
                    .config
                    .zlm
                    .as_ref()
                    .and_then(|cfg| cfg.servers.first().map(|sv| sv.ip.clone()))
                    .unwrap_or_else(|| "127.0.0.1".to_string())),
            );
        }
    }

    if !reachable {
        // 返回 data 的同时给出**HTTP 层错误**：前端拦截器会把 msg 弹出来，
        // 用户能直接看到是"连不上"还是"secret 不对"。
        let msg = payload
            .get("probeError")
            .and_then(|v| v.as_str())
            .unwrap_or("节点不可达")
            .to_string();
        return Err(AppError::business(
            ErrorCode::Error500,
            format!("媒体节点 {ip}:{http_port} 检测失败: {msg}"),
        ));
    }
    Ok(Json(ApiResult::success(payload)))
}

/// GET /api/server/media_server/record/check
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MediaServerRecordCheckQuery {
    pub ip: Option<String>,
    pub port: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/server/media_server/record/check",
    tag = "system",
    operation_id = "server_media_server_record_check",
    summary = "媒体节点录像辅助端口检测",
    params(MediaServerRecordCheckQuery),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_record_check(
    State(state): State<AppState>,
    Query(q): Query<MediaServerRecordCheckQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let reachable = state.zlm_client.as_ref().map(|_| true).unwrap_or(false);
    Json(ApiResult::success(serde_json::json!({
        "success": reachable,
        "ip": q.ip,
        "port": q.port,
        "recordAssistPort": q.port.unwrap_or(0),
    })))
}

/// POST /api/server/media_server/save - 添加或更新媒体服务器
#[derive(Debug, Deserialize, serde::Serialize, utoipa::ToSchema)]
pub struct MediaServerSaveBody {
    pub id: Option<String>,
    pub ip: Option<String>,
    #[serde(alias = "hookIp")]
    pub hook_ip: Option<String>,
    #[serde(alias = "sdpIp")]
    pub sdp_ip: Option<String>,
    #[serde(alias = "streamIp")]
    pub stream_ip: Option<String>,
    #[serde(alias = "httpPort")]
    pub http_port: Option<i32>,
    #[serde(alias = "httpSSlPort")]
    #[serde(alias = "httpSslPort")]
    pub http_ssl_port: Option<i32>,
    pub secret: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    #[serde(alias = "autoConfig")]
    pub auto_config: Option<bool>,
    #[serde(alias = "rtmpPort")]
    pub rtmp_port: Option<i32>,
    #[serde(alias = "rtmpSSlPort")]
    #[serde(alias = "rtmpSslPort")]
    pub rtmp_ssl_port: Option<i32>,
    #[serde(alias = "rtspPort")]
    pub rtsp_port: Option<i32>,
    #[serde(alias = "rtspSSLPort")]
    #[serde(alias = "rtspSslPort")]
    pub rtsp_ssl_port: Option<i32>,
    #[serde(alias = "rtpEnable")]
    pub rtp_enable: Option<bool>,
    #[serde(alias = "rtpPortRange")]
    pub rtp_port_range: Option<String>,
    #[serde(alias = "sendRtpPortRange")]
    pub send_rtp_port_range: Option<String>,
    /// WebRTC 对外通告 IP（ZLM `rtc.externIP`）。桥接/容器部署下必填：
    /// 不填的话浏览器拿到的 ICE 候选是 ZLM 内网地址，WebRTC 永远连不上。
    #[serde(alias = "rtcExternIp", alias = "rtcExternIP")]
    pub rtc_extern_ip: Option<String>,
    #[serde(alias = "rtpProxyPort")]
    pub rtp_proxy_port: Option<i32>,
    #[serde(alias = "recordAssistPort")]
    pub record_assist_port: Option<i32>,
    #[serde(alias = "defaultServer")]
    pub default_server: Option<bool>,
    /// 是否参与选路（前端媒体节点编辑弹窗里的"启用"开关）
    pub enabled: Option<bool>,
}

#[utoipa::path(
    post,
    path = "/api/server/media_server/save",
    tag = "system",
    operation_id = "server_media_server_save",
    summary = "新增或更新媒体节点",
    request_body = MediaServerSaveBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_save(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<MediaServerSaveBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id = body
        .id
        .unwrap_or_else(|| format!("media_server_{}", chrono::Utc::now().timestamp_millis()));
    let ip = body.ip.unwrap_or_else(|| "127.0.0.1".to_string());
    let http_port = body.http_port.unwrap_or(8080);
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    // 检查是否已存在
    let existing = get_media_server_by_id(&state.pool, &id).await?;

    if existing.is_some() {
        let affected = media_server::update(
            &state.pool,
            &id,
            Some(&ip),
            body.hook_ip.as_deref(),
            Some(http_port),
            &now,
        )
        .await?;
        crate::handlers::require_affected(affected, "媒体节点", &id)?;
    } else {
        // 添加
        media_server::add(&state.pool, &id, &ip, http_port, &now).await?;
    }

    if state.pool.dialect().is_postgres() {
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(
                r#"UPDATE gb_media_server SET
               hook_ip = COALESCE($1, hook_ip),
               sdp_ip = COALESCE($2, sdp_ip),
               stream_ip = COALESCE($3, stream_ip),
               http_ssl_port = COALESCE($4, http_ssl_port),
               secret = COALESCE($5, secret),
               type = COALESCE($6, type),
               auto_config = COALESCE($7, auto_config),
               rtmp_port = COALESCE($8, rtmp_port),
               rtmp_ssl_port = COALESCE($9, rtmp_ssl_port),
               rtsp_port = COALESCE($10, rtsp_port),
               rtsp_ssl_port = COALESCE($11, rtsp_ssl_port),
               rtp_enable = COALESCE($12, rtp_enable),
               rtp_port_range = COALESCE($13, rtp_port_range),
               send_rtp_port_range = COALESCE($14, send_rtp_port_range),
               rtp_proxy_port = COALESCE($15, rtp_proxy_port),
               record_assist_port = COALESCE($16, record_assist_port),
               default_server = COALESCE($17, default_server),
               enabled = COALESCE($18, enabled),
               rtc_extern_ip = COALESCE($19, rtc_extern_ip),
               update_time = $20
               WHERE id = $21"#,
            )
            .bind(body.hook_ip.as_deref())
            .bind(body.sdp_ip.as_deref())
            .bind(body.stream_ip.as_deref())
            .bind(body.http_ssl_port)
            .bind(body.secret.as_deref())
            .bind(body.type_.as_deref())
            .bind(body.auto_config)
            .bind(body.rtmp_port)
            .bind(body.rtmp_ssl_port)
            .bind(body.rtsp_port)
            .bind(body.rtsp_ssl_port)
            .bind(body.rtp_enable)
            .bind(body.rtp_port_range.as_deref())
            .bind(body.send_rtp_port_range.as_deref())
            .bind(body.rtp_proxy_port)
            .bind(body.record_assist_port)
            .bind(body.default_server)
            .bind(body.enabled)
            .bind(body.rtc_extern_ip.as_deref())
            .bind(&now)
            .bind(&id)
            .execute(p)
        })?;
    }
    // 2026-09-12：SQLite 与 MySQL 占位符语法一致，故共用同一分支。
    // 此前只 cfg(mysql)，导致默认 SQLite 部署下扩展字段（secret / 各类端口 /
    // rtp_port_range 等）被**静默丢弃**。
    if state.pool.dialect().is_mysql() || state.pool.dialect().is_sqlite() {
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(&state.pool.sql(
                r#"UPDATE gb_media_server SET
               hook_ip = COALESCE(?, hook_ip),
               sdp_ip = COALESCE(?, sdp_ip),
               stream_ip = COALESCE(?, stream_ip),
               http_ssl_port = COALESCE(?, http_ssl_port),
               secret = COALESCE(?, secret),
               type = COALESCE(?, type),
               auto_config = COALESCE(?, auto_config),
               rtmp_port = COALESCE(?, rtmp_port),
               rtmp_ssl_port = COALESCE(?, rtmp_ssl_port),
               rtsp_port = COALESCE(?, rtsp_port),
               rtsp_ssl_port = COALESCE(?, rtsp_ssl_port),
               rtp_enable = COALESCE(?, rtp_enable),
               rtp_port_range = COALESCE(?, rtp_port_range),
               send_rtp_port_range = COALESCE(?, send_rtp_port_range),
               rtp_proxy_port = COALESCE(?, rtp_proxy_port),
               record_assist_port = COALESCE(?, record_assist_port),
               default_server = COALESCE(?, default_server),
               enabled = COALESCE(?, enabled),
               rtc_extern_ip = COALESCE(?, rtc_extern_ip),
               update_time = ?
               WHERE id = ?"#,
            ))
            .bind(body.hook_ip.as_deref())
            .bind(body.sdp_ip.as_deref())
            .bind(body.stream_ip.as_deref())
            .bind(body.http_ssl_port)
            .bind(body.secret.as_deref())
            .bind(body.type_.as_deref())
            .bind(body.auto_config)
            .bind(body.rtmp_port)
            .bind(body.rtmp_ssl_port)
            .bind(body.rtsp_port)
            .bind(body.rtsp_ssl_port)
            .bind(body.rtp_enable)
            .bind(body.rtp_port_range.as_deref())
            .bind(body.send_rtp_port_range.as_deref())
            .bind(body.rtp_proxy_port)
            .bind(body.record_assist_port)
            .bind(body.default_server)
            .bind(body.enabled)
            .bind(body.rtc_extern_ip.as_deref())
            .bind(&now)
            .bind(&id)
            .execute(p)
        })?;
    }

    let auto_config = body.auto_config.unwrap_or(true);
    let mut zlm_hook_errors = Vec::new();
    if auto_config {
        let client = state.get_zlm_client(Some(&id)).unwrap_or_else(|| {
            std::sync::Arc::new(crate::zlm::ZlmClient::new(
                &ip,
                http_port as u16,
                body.secret.as_deref().unwrap_or_default(),
            ))
        });
        zlm_hook_errors = configure_zlm_hooks(&state, &id, &client).await;
        // 保存即生效：rtc.externIP 变化后立刻下发并回读校验，
        // 否则要等下一轮健康检查（最长 10s，且节点已在线时不会重新推送配置）。
        if let Some(ip) = body
            .rtc_extern_ip
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match client
                .set_server_config_verified(&client.secret, "rtc.externIP", ip)
                .await
            {
                Ok(true) => tracing::info!("媒体节点 {id} 的 rtc.externIP 已设为 {ip}"),
                Ok(false) => tracing::warn!("媒体节点 {id} 的 rtc.externIP 未生效: {ip}"),
                Err(e) => tracing::warn!("媒体节点 {id} 下发 rtc.externIP 失败: {e}"),
            }
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "id": id,
        "autoConfig": auto_config,
        "hookConfigured": auto_config && zlm_hook_errors.is_empty(),
        "hookErrors": zlm_hook_errors,
        "message": "保存成功"
    }))))
}

/// DELETE /api/server/media_server/delete
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MediaServerDeleteQuery {
    pub id: Option<String>,
}

#[utoipa::path(
    delete,
    path = "/api/server/media_server/delete",
    tag = "system",
    operation_id = "server_media_server_delete",
    summary = "删除媒体节点",
    params(MediaServerDeleteQuery),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "媒体节点不存在", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_delete(
    State(state): State<AppState>,
    Query(q): Query<MediaServerDeleteQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id = q.id.as_deref().unwrap_or("").trim().to_string();
    if id.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 id 参数"));
    }
    let affected = media_server::delete_by_id(&state.pool, &id).await?;
    crate::handlers::require_affected(affected, "媒体节点", &id)?;
    Ok(Json(ApiResult::success(serde_json::json!({
        "id": id,
        "message": "删除成功"
    }))))
}

/// GET /api/server/media_server/media_info
#[allow(non_snake_case)]
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MediaInfoQuery {
    pub app: Option<String>,
    pub stream: Option<String>,
    pub mediaServerId: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/server/media_server/media_info",
    tag = "system",
    operation_id = "server_media_server_media_info",
    summary = "查询 ZLM 媒体流信息（getMediaInfo）",
    params(MediaInfoQuery),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_media_info(
    State(state): State<AppState>,
    Query(q): Query<MediaInfoQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let app = q.app.as_deref().unwrap_or("");
    let stream = q.stream.as_deref().unwrap_or("");
    if app.is_empty() || stream.is_empty() {
        return Err(AppError::business(
            ErrorCode::Error400,
            "缺少 app 或 stream 参数",
        ));
    }

    // 选择 ZLM 客户端
    let zlm_client = if let Some(ref ms_id) = q.mediaServerId {
        state.get_zlm_client(Some(ms_id)).clone()
    } else {
        state.get_zlm_client(None)
    };

    let client = zlm_client.ok_or_else(|| {
        AppError::business(ErrorCode::Error404, "未配置 ZLM 客户端或媒体服务器不存在")
    })?;

    // 常见默认参数：rtmp, __defaultVhost__
    let schema = "rtmp";
    let vhost = "__defaultVhost__";

    match client.get_media_info(schema, vhost, app, stream).await {
        Ok(Some(info)) => {
            let value = serde_json::to_value(info).unwrap_or(serde_json::Value::Null);
            Ok(Json(ApiResult::success(value)))
        }
        Ok(None) => Ok(Json(ApiResult::success(serde_json::Value::Null))),
        Err(e) => Err(AppError::business(
            ErrorCode::Error500,
            format!("ZLM 请求失败: {}", e),
        )),
    }
}

/// GET /api/server/media_server/load
///
/// 返回 dashboard `ConsoleNodeLoad.vue` 期望的数组：
///   [
///     {id, push, proxy, gbReceive, gbSend},
///     ...
///   ]
/// - `push`    : 当前在线的推流数（按 media_server_id 过滤，pushing=true）
/// - `proxy`   : 当前在线的拉流代理数（同上）
/// - `gbReceive`: 国标收流数（从 ZLM getServerStats 中取常见键，找不到为 0）
/// - `gbSend`   : 国标推流数（同上）
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MediaServerLoadQuery {
    /// 只看某个节点。早期实现的 `getMediaLoad()` 无入参（返回全部节点），
    /// 但本平台控制台是**按节点逐张卡片**取值的，不给 id 就只能拿到整个数组，
    /// 调用方再 `arr[0]` 就会把第一个节点的流量显示到每一张卡片上。
    pub id: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/server/media_server/load",
    tag = "system",
    operation_id = "server_media_server_load",
    summary = "媒体节点负载（推流 / 代理 / 国标收流 / 国标推流）",
    params(MediaServerLoadQuery),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_server_load(
    State(state): State<AppState>,
    Query(q): Query<MediaServerLoadQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    // gbReceive / gbSend 改用**本进程内存里的权威计数**：
    //   * gbReceive = 活跃的 GB28181 INVITE 会话（设备 → 平台收流）
    //   * gbSend    = 活跃的级联 SendRtp 会话（平台 → 上级推流）
    //
    // 修正：此前这两个数字是从 ZLM `getServerStats` 里按
    // `MediaStreamCount` / `MediaSenderCount` / `sendRtpCount` 等键名取的 ——
    // 这些键名是凭空猜的（ZLM 的 getServerStats 不返回它们），因此
    // `gbReceive`/`gbSend` 在任何部署下都恒为 0；同时为了让这个**被控制台轮询**
    // 的接口去取那两个不存在的键，每个 ZLM 节点还要多等一次 HTTP 往返，
    // ZLM 不可达时每节点要等满客户端超时，接口整体线性变慢。
    let (gb_receive, gb_send) = match state.sip_server.as_ref() {
        Some(sip) => (
            sip.invite_session_manager()
                .get_active_sessions()
                .await
                .len(),
            sip.send_rtp_manager().active_count(),
        ),
        None => (0, 0),
    };

    let wanted = q.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut server_loads = Vec::new();
    for server_id in state.list_zlm_servers() {
        if let Some(w) = wanted {
            if w != server_id {
                continue;
            }
        }
        // 每节点的推流 / 拉流代理数来自数据库（由 ZLM on_stream_changed 钩子
        // 写入 media_server_id），是真实且按节点归属的。
        let push = db::stream_push::count_all(&state.pool, Some(&server_id), Some(true), None)
            .await
            .unwrap_or(0);
        let proxy = db::stream_proxy::count_all(&state.pool, Some(&server_id), Some(true), None)
            .await
            .unwrap_or(0);

        server_loads.push(serde_json::json!({
            "id": server_id,
            "push": push,
            "proxy": proxy,
            // GB 收发会话目前没有按媒体节点归属的信息（InviteSession /
            // SendRtpSession 都不记录 media_server_id），因此这两项是
            // 本进程的全局真实值；多节点部署下各节点行会显示相同的数字，
            // 而不是此前那个恒为 0 的假值。
            "gbReceive": gb_receive,
            "gbSend": gb_send,
        }));
    }

    // Return array directly for frontend
    Json(ApiResult::success(serde_json::Value::Array(server_loads)))
}

/// GET /api/server/map/model-icon/list
#[utoipa::path(
    get,
    path = "/api/server/map/model-icon/list",
    tag = "system",
    operation_id = "server_map_model_icon_list",
    summary = "地图设备模型图标列表",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_model_icon_list() -> Json<ApiResult<Vec<serde_json::Value>>> {
    Json(ApiResult::success(vec![
        serde_json::json!({
            "id": "camera",
            "name": "标准枪机",
            "icon": "el-icon-video-camera"
        }),
        serde_json::json!({
            "id": "ptz",
            "name": "云台球机",
            "icon": "el-icon-camera"
        }),
        serde_json::json!({
            "id": "vehicle",
            "name": "车载终端",
            "icon": "el-icon-truck"
        }),
    ]))
}

/// Phase 4.5: 统一流视图 —— 一次性聚合 `gb_stream_push` + `gb_stream_proxy` 两表，
/// 通过 `StreamState` trait 屏蔽表差异，返回统一 JSON。
///
/// GET /api/server/stream/all
#[utoipa::path(
    get,
    path = "/api/server/stream/all",
    tag = "system",
    operation_id = "server_stream_all",
    summary = "统一流视图（推流 / 拉流代理 / 国标会话 / 级联推流）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn list_all_streams(
    State(state): State<AppState>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let mut unified: Vec<serde_json::Value> = Vec::new();

    // 1) 推流表
    match stream_push::list_paged(&state.pool, 1, 200, None, None, None).await {
        Ok(pushes) => {
            for s in pushes {
                unified.push(stream_state_to_json("push", &s));
            }
        }
        Err(e) => {
            tracing::warn!("list_all_streams: stream_push query failed: {}", e);
        }
    }

    // 2) 代理拉流表
    match stream_proxy::list_paged(&state.pool, 1, 200, None, None, None).await {
        Ok(proxies) => {
            for s in proxies {
                unified.push(stream_state_to_json("proxy", &s));
            }
        }
        Err(e) => {
            tracing::warn!("list_all_streams: stream_proxy query failed: {}", e);
        }
    }

    // 3) GB28181 INVITE 会话（实时/回放/下载/对讲）+ 级联 SendRtp
    //
    //    这两类流不落库：INVITE 会话在 `InviteSessionManager` 里，
    //    级联推流在 `SendRtpManager`（内存 DashMap）里。
    //    此前这里留了一条 "TODO(phase-5): 等 gb_send_rtp 建表" 的注释，
    //    导致设计文档 §7.4 要求的四类流只返回了 push + proxy 两类；
    //    实际上根本不需要建表，两个管理器都能直接列举。
    if let Some(ref sip) = state.sip_server {
        for s in sip.invite_session_manager().get_active_sessions().await {
            unified.push(stream_state_to_json("gb", &s));
        }
        for s in sip.send_rtp_manager().list_all() {
            unified.push(stream_state_to_json("send_rtp", &s));
        }
    }

    // 4) 汇总统计
    let active_count = unified
        .iter()
        .filter(|v| {
            v.get("is_active")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
        })
        .count();

    Ok(Json(ApiResult::success(serde_json::json!({
        "total": unified.len(),
        "active": active_count,
        "items": unified,
    }))))
}

/// 通用辅助：把任何 `StreamState` 实现序列化为统一 JSON。
fn stream_state_to_json(kind: &str, s: &dyn StreamState) -> serde_json::Value {
    serde_json::json!({
        "kind": kind,
        "stream_id": s.stream_id(),
        "app": s.app(),
        "status": s.status().as_str(),
        "is_active": s.status().is_active(),
        "media_server_id": s.media_server_id(),
        "device_id": s.device_id(),
        "channel_id": s.channel_id(),
    })
}

/// 从 ZLM `getServerConfig` 的扁平键值对里提取 `media_server/check` 的探测字段。
///
/// 独立成纯函数是为了能被单测直接覆盖：这里写错过一次 —— `streamIp` 取了
/// `general.streamNoneReaderDelayMS`（"无人观看多久后触发 hook"，单位毫秒）。
/// 那个键永远有值（默认 20000），于是：
///
/// 1. 前端"添加流媒体节点"表单里的 **流媒体流IP** 被自动填成 `20000`；
/// 2. 保存后写进 `gb_media_server.stream_ip`；
/// 3. `SipServer::new` 把它交给 `NatHelper` 当作对外流媒体 IP，
///    SDP 的 `c=INET IP4 20000` 就这样下发给设备 —— 设备往一个非法地址推流，
///    在 NAT/多网卡部署下播放必然失败，且日志上完全看不出原因。
///
/// 现在的口径：**ZLM 的 config.ini 里没有"流 IP"这个配置项**
/// （`[general]` 只有 enableVhost / flowThreshold / maxStreamWaitMS /
/// streamNoneReaderDelayMS / resetWhenRePlay / mergeWriteMS / mediaServerId /
/// wait_track_ready_ms / wait_add_track_ms / unready_frame_cache），
/// 因此这里返回空串，由调用方的兜底逻辑填成配置里的 ZLM 节点 IP。
fn media_server_probe_fields(
    configs: &std::collections::HashMap<String, String>,
) -> Vec<(String, serde_json::Value)> {
    let get_i32 = |key: &str| configs.get(key).and_then(|v| i32::from_str(v).ok());
    let get_bool = |key: &str| {
        configs
            .get(key)
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE"))
    };

    vec![
        (
            "hookIp".to_string(),
            json!(configs.get("hook.hookIp").cloned().unwrap_or_default()),
        ),
        (
            "sdpIp".to_string(),
            json!(configs.get("rtp_proxy.sdp_ip").cloned().unwrap_or_default()),
        ),
        // 语义上"流媒体对外 IP"由部署环境决定（ZLM 并不知道自己被 NAT 成了
        // 什么地址），只能由用户填写或由节点配置兜底 —— 不猜 ZLM 的键。
        (
            "streamIp".to_string(),
            json!(configs.get("general.streamip").cloned().unwrap_or_default()),
        ),
        (
            "httpSSlPort".to_string(),
            json!(get_i32("http.sslport").unwrap_or(443)),
        ),
        (
            "rtmpPort".to_string(),
            json!(get_i32("rtmp.port").unwrap_or(1935)),
        ),
        (
            "rtmpSSlPort".to_string(),
            json!(get_i32("rtmp.sslport").unwrap_or(0)),
        ),
        (
            "rtspPort".to_string(),
            json!(get_i32("rtsp.port").unwrap_or(554)),
        ),
        (
            "rtspSSLPort".to_string(),
            json!(get_i32("rtsp.sslport").unwrap_or(0)),
        ),
        (
            "recordAssistPort".to_string(),
            json!(get_i32("record.port").unwrap_or(0)),
        ),
        (
            "rtpEnable".to_string(),
            json!(get_bool("rtp_proxy.port_range").unwrap_or(false)),
        ),
    ]
}

#[cfg(test)]
mod media_server_probe_tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn field<'a>(fields: &'a [(String, serde_json::Value)], name: &str) -> &'a serde_json::Value {
        &fields
            .iter()
            .find(|(k, _)| k == name)
            .unwrap_or_else(|| panic!("缺少探测字段 {}", name))
            .1
    }

    /// 回归：`streamNoneReaderDelayMS` 是"无人观看延迟(ms)"，
    /// 绝不能被当成流媒体 IP。
    #[test]
    fn stream_ip_is_never_the_none_reader_delay() {
        let c = cfg(&[
            ("general.streamNoneReaderDelayMS", "20000"),
            ("hook.hookIp", "10.0.0.5"),
            ("rtp_proxy.sdp_ip", "203.0.113.7"),
        ]);
        let fields = media_server_probe_fields(&c);
        assert_eq!(field(&fields, "streamIp"), &json!(""));
        assert_ne!(field(&fields, "streamIp"), &json!("20000"));
        // 相邻字段不能被"顺手"写错
        assert_eq!(field(&fields, "hookIp"), &json!("10.0.0.5"));
        assert_eq!(field(&fields, "sdpIp"), &json!("203.0.113.7"));
    }

    #[test]
    fn probe_fields_map_ports_and_flags() {
        let c = cfg(&[
            ("http.sslport", "8443"),
            ("rtmp.port", "1936"),
            ("rtsp.port", "8554"),
            ("record.port", "9102"),
            ("rtp_proxy.port_range", "1"),
        ]);
        let fields = media_server_probe_fields(&c);
        assert_eq!(field(&fields, "httpSSlPort"), &json!(8443));
        assert_eq!(field(&fields, "rtmpPort"), &json!(1936));
        assert_eq!(field(&fields, "rtspPort"), &json!(8554));
        assert_eq!(field(&fields, "recordAssistPort"), &json!(9102));
        assert_eq!(field(&fields, "rtpEnable"), &json!(true));
    }

    /// ZLM 没给的端口/开关必须有确定的默认值，而不是 null 或缺字段。
    #[test]
    fn probe_fields_have_stable_defaults() {
        let fields = media_server_probe_fields(&cfg(&[]));
        assert_eq!(field(&fields, "httpSSlPort"), &json!(443));
        assert_eq!(field(&fields, "rtmpPort"), &json!(1935));
        assert_eq!(field(&fields, "rtspPort"), &json!(554));
        assert_eq!(field(&fields, "rtmpSSlPort"), &json!(0));
        assert_eq!(field(&fields, "rtspSSLPort"), &json!(0));
        assert_eq!(field(&fields, "recordAssistPort"), &json!(0));
        assert_eq!(field(&fields, "rtpEnable"), &json!(false));
        assert_eq!(field(&fields, "hookIp"), &json!(""));
        assert_eq!(field(&fields, "sdpIp"), &json!(""));
        assert_eq!(field(&fields, "streamIp"), &json!(""));
        assert_eq!(fields.len(), 10);
    }
}

#[cfg(test)]
mod media_server_contract_tests {
    use super::*;
    use crate::test_support::app_state;

    #[tokio::test]
    async fn media_server_list_never_serializes_saved_secret() {
        let state = app_state().await;
        media_server::add(
            &state.pool,
            "ms-secret",
            "127.0.0.1",
            8080,
            "2026-01-01 00:00:00",
        )
        .await
        .unwrap();
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(
                "UPDATE gb_media_server SET secret = 'sentinel-zlm-secret' WHERE id = 'ms-secret'",
            )
            .execute(p)
        })
        .unwrap();
        let list = media_server_list(State(state)).await.unwrap();
        let serialized = serde_json::to_string(&list.0).unwrap();
        assert!(!serialized.contains("sentinel-zlm-secret"));
    }

    #[tokio::test]
    async fn media_server_probe_error_never_contains_secret() {
        let state = app_state().await;
        let err = media_server_check(
            State(state),
            Query(MediaServerCheckQuery {
                id: None,
                ip: Some("127.0.0.1".to_string()),
                port: Some(1),
                secret: Some("sentinel-zlm-secret".to_string()),
                type_: None,
            }),
        )
        .await
        .expect_err("端口 1 不可达");
        assert!(!format!("{err}").contains("sentinel-zlm-secret"));
    }

    /// `check` 必须能用 `id` 定位节点；此前 DTO 里没有这个字段，
    /// 前端点哪个节点都在探测兜底的 127.0.0.1:80。
    #[test]
    fn check_query_accepts_id_and_explicit_params() {
        let by_id: MediaServerCheckQuery =
            serde_json::from_value(serde_json::json!({"id": "ms-1"})).unwrap();
        assert_eq!(by_id.id.as_deref(), Some("ms-1"));

        let explicit: MediaServerCheckQuery = serde_json::from_value(serde_json::json!({
            "ip": "10.0.0.1", "httpPort": 8080, "secret": "s", "type": "zlm"
        }))
        .unwrap();
        assert_eq!(explicit.ip.as_deref(), Some("10.0.0.1"));
        assert_eq!(explicit.port, Some(8080));
    }

    /// 不存在的 id 应 404，而不是静默去探测 127.0.0.1。
    #[tokio::test]
    async fn check_unknown_id_returns_404() {
        let state = app_state().await;
        let err = media_server_check(
            State(state.clone()),
            Query(MediaServerCheckQuery {
                id: Some("nope".to_string()),
                ip: None,
                port: None,
                secret: None,
                type_: None,
            }),
        )
        .await
        .expect_err("未知节点应报错");
        assert!(matches!(err, AppError::Business(_, _)));
    }

    /// 节点不可达时必须**报错**（前端据此提示原因），而不是回一个"成功"的空壳
    /// ——此前 data 里既没有 code 也没有 msg，前端按 `data.code === 0` 判断，
    /// 于是无论连通与否都弹「检测失败」。
    #[tokio::test]
    async fn check_unreachable_node_reports_error() {
        let state = app_state().await;
        media_server::add(&state.pool, "ms-1", "127.0.0.1", 1, "2026-01-01 00:00:00")
            .await
            .unwrap();
        let err = media_server_check(
            State(state.clone()),
            Query(MediaServerCheckQuery {
                id: Some("ms-1".to_string()),
                ip: None,
                port: None,
                secret: None,
                type_: None,
            }),
        )
        .await
        .expect_err("端口 1 上不可能有 ZLM");
        match err {
            AppError::Business(_, msg) => {
                assert!(msg.contains("127.0.0.1:1"), "错误信息应指出探测目标: {msg}");
            }
            other => panic!("期望业务错误，得到 {other:?}"),
        }
    }

    /// `enabled` 必须真的落库：此前 DTO、结构体、schema 都没有这一列，
    /// 编辑弹窗里的"启用"开关保存后被静默丢弃。
    #[tokio::test]
    async fn save_persists_enabled_flag() {
        let state = app_state().await;
        media_server::ensure_columns(&state.pool).await.unwrap();

        let body: MediaServerSaveBody = serde_json::from_value(serde_json::json!({
            "id": "ms-1", "ip": "127.0.0.1", "httpPort": 8080, "secret": "s",
            "enabled": false, "autoConfig": false
        }))
        .unwrap();
        let _ = media_server_save(State(state.clone()), JsonOrEnvelope(body))
            .await
            .unwrap();

        let row = get_media_server_by_id(&state.pool, "ms-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.enabled, Some(false), "禁用状态必须落库");

        // 停用后不应出现在"在线可选节点"里（node 选择/负载均衡都会用它）
        let online = media_server::list_online_servers(&state.pool)
            .await
            .unwrap();
        assert!(online.iter().all(|m| m.id != "ms-1"), "停用节点不该被选路");
    }

    /// `load` 支持按 id 过滤（此前忽略入参，调用方取 `arr[0]` 会把第一个节点的
    /// 流量显示到每一张卡片上）。
    #[tokio::test]
    async fn load_can_filter_by_id() {
        let state = app_state().await;
        let all = media_server_load(
            State(state.clone()),
            Query(MediaServerLoadQuery { id: None }),
        )
        .await;
        let arr = all.0.data.unwrap();
        let total = arr.as_array().map(|a| a.len()).unwrap_or(0);

        let filtered = media_server_load(
            State(state.clone()),
            Query(MediaServerLoadQuery {
                id: Some("does-not-exist".to_string()),
            }),
        )
        .await;
        assert_eq!(
            filtered.0.data.unwrap().as_array().unwrap().len(),
            0,
            "过滤不存在的 id 应返回空数组（而不是全量 {total} 条）"
        );

        // 每个元素都必须带 id（前端按 id 配对）
        if let Some(list) = arr.as_array() {
            for item in list {
                assert!(item.get("id").is_some());
                assert!(item.get("gbReceive").is_some());
            }
        }
    }
}

#[cfg(test)]
mod system_info_contract_tests {
    #[test]
    fn advertised_ip_prefers_configured_address_and_falls_back_for_wildcard() {
        use super::advertised_host_ip;
        let detected = Some("172.18.0.3".parse().unwrap());
        assert_eq!(
            advertised_host_ip(Some("192.168.3.87"), detected).as_deref(),
            Some("192.168.3.87")
        );
        assert_eq!(
            advertised_host_ip(Some("0.0.0.0"), detected).as_deref(),
            Some("172.18.0.3")
        );
    }
    use super::*;
    use crate::test_support::app_state;

    /// 前端「系统信息」页与 dashboard 读的是**标量**字段：
    /// `cpu_usage` / `memory` / `disk[].total|used` / `version` / `buildTime` /
    /// 资源计数。`cpu`/`mem`/`net` 是折线图的历史采样数组，不是标量。
    #[tokio::test]
    async fn system_info_returns_scalars_and_arrays() {
        let state = app_state().await;
        let res = system_info(State(state.clone())).await;
        let d = res.0.data.expect("data");

        // 折线图数组
        assert!(d["cpu"].is_array(), "cpu 应是历史采样数组");
        assert!(d["mem"].is_array());
        assert!(d["net"].is_array());
        assert!(d["netTotal"].is_number());

        // 标量使用率
        assert!(d["cpu_usage"].is_number(), "cpu_usage 是当前 CPU 百分比");
        assert!(d["mem_usage"].is_number());
        assert!(d["disk_usage"].is_number());

        // 「系统信息」页内存卡片：memory.total/used 是字节
        assert!(
            d["memory"]["total"].is_number(),
            "memory.total 缺失 → 卡片恒 0%"
        );
        assert!(d["memory"]["used"].is_number());
        assert!(d["memory"]["free"].is_number());
        assert!(d["memory"]["mem"].is_array(), "memory.mem 是历史采样数组");

        // 磁盘卡片：total/used 字节；dashboard 柱状图用 use/free（GB）
        let disk0 = &d["disk"][0];
        assert!(
            disk0["total"].is_number(),
            "disk[].total 缺失 → 磁盘卡片恒 0%"
        );
        assert!(disk0["used"].is_number());
        assert!(disk0["use"].is_number(), "dashboard 柱状图读 use(GB)");

        assert!(d["version"].is_string());
        assert!(d["buildTime"].is_string());
        assert!(d["network"].is_array());

        // 资源统计（页面三行 + dashboard 在线设备）
        for key in [
            "mediaServerCount",
            "deviceOnline",
            "deviceTotal",
            "channelOnline",
            "channelTotal",
        ] {
            assert!(d[key].is_number(), "{key} 应为数字");
        }
    }

    /// 资源计数必须是**真实**的设备/通道/节点数，而不是恒 0。
    #[tokio::test]
    async fn system_info_resource_counts_match_db() {
        let state = app_state().await;
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(
                "INSERT INTO gb_device (device_id, name, on_line, create_time, update_time) \
                 VALUES ('34020000001320000001', 'dev1', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            )
            .execute(p)
        })
        .unwrap();

        let res = system_info(State(state.clone())).await;
        let d = res.0.data.unwrap();
        assert_eq!(d["deviceTotal"], 1);
        assert_eq!(d["deviceOnline"], 1);
        assert_eq!(
            d["mediaServerCount"],
            crate::db::media_server::count_all(&state.pool)
                .await
                .unwrap()
        );
    }
}

#[cfg(test)]
mod log_export_contract_tests {
    use super::*;
    use crate::test_support::app_state;

    /// 构造一个**管理员**身份的请求头。
    ///
    /// `/api/log/list` 自 2026-10-25 起要求管理员（系统日志里有内部错误细节，
    /// 且历史上曾把 JWT 签名密钥原文写进过告警 —— 普通用户能导日志 = 能提权）。
    /// 测试库里由 schema 种了 `admin` 用户（role_id=1，authority='0'）。
    fn admin_headers(state: &crate::AppState) -> axum::http::HeaderMap {
        let jwt = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes());
        let token = jwt.create_token("admin", 60).expect("create admin token");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("access-token", token.parse().expect("header value"));
        headers
    }

    /// `?format=csv` 必须真的返回 CSV 附件 —— 此前 `format` 被静默丢弃，
    /// 接口回 JSON 而前端把它存成 `.csv`。
    #[tokio::test]
    async fn log_list_format_csv_returns_csv_attachment() {
        let state = app_state().await;
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(
                "INSERT INTO gb_log (time, level, logger, thread, message, source) \
                 VALUES ('2026-01-01 00:00:00.000', 'ERROR', 'gbserver::x', 't1', 'boom, \"quoted\"', 'src/x.rs:1')",
            )
            .execute(p)
        })
        .unwrap();

        let res = crate::handlers::stub::log_list(
            State(state.clone()),
            admin_headers(&state),
            Query(crate::handlers::stub::LogListQuery {
                page: None,
                count: None,
                query: None,
                log_type: None,
                start_time: None,
                end_time: None,
                level: None,
                format: Some("csv".to_string()),
            }),
        )
        .await
        .expect("csv export");

        assert_eq!(
            res.headers().get(axum::http::header::CONTENT_TYPE).unwrap(),
            "text/csv; charset=utf-8"
        );
        assert!(res
            .headers()
            .get(axum::http::header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("gbserver-log-"));
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.starts_with('\u{feff}'), "CSV 应带 UTF-8 BOM");
        assert!(text.contains("id,time,level,logger,thread,source,message"));
        assert!(text.contains("\"boom, \"\"quoted\"\"\""));
    }

    /// 不传 format 时仍然是原来的 JSON 分页契约。
    #[tokio::test]
    async fn log_list_without_format_still_returns_json() {
        let state = app_state().await;
        let res = crate::handlers::stub::log_list(
            State(state.clone()),
            admin_headers(&state),
            Query(crate::handlers::stub::LogListQuery {
                page: Some(1),
                count: Some(10),
                query: None,
                log_type: None,
                start_time: None,
                end_time: None,
                level: None,
                format: None,
            }),
        )
        .await
        .expect("json list");
        assert!(res
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json"));
    }
}

/// `GET /api/server/shutdown` —— 关闭服务进程。
///
/// 早期实现是 `System.exit(1)`。这里同样真的退出进程，但**先让响应发出去**：
/// 直接 `exit` 会让客户端拿到连接被重置而不是"已受理"。
/// 用一个短延时任务退出，业务数据（SQLite WAL / Redis）在进程退出时由
/// SQLx/连接池正常收尾。
#[utoipa::path(
    get,
    path = "/api/server/shutdown",
    tag = "system",
    operation_id = "server_shutdown",
    summary = "关闭服务（1 秒后退出进程）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn server_shutdown() -> Json<ApiResult<serde_json::Value>> {
    tracing::warn!("收到 /api/server/shutdown：1 秒后退出进程");
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        tracing::warn!("shutdown：进程退出");
        std::process::exit(0);
    });
    Json(ApiResult::success(serde_json::json!({
        "message": "服务将在 1 秒后关闭",
        "shutdown": true,
    })))
}

#[cfg(test)]
mod affected_rows_guard_tests {
    use super::*;
    use axum::extract::State;
    use axum::response::IntoResponse;

    /// 删一个不存在的媒体节点必须回 404，不能回「删除成功」。
    #[tokio::test]
    async fn deleting_a_missing_media_server_is_a_404() {
        let state = crate::test_support::app_state().await;
        let error = media_server_delete(
            State(state),
            Query(MediaServerDeleteQuery {
                id: Some("no-such-media-server".into()),
            }),
        )
        .await
        .expect_err("a missing media server must not be reported as deleted");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::NOT_FOUND
        );
    }

    /// media_server/save 的更新分支：预检查命中、写侧影响 0 行（并发删除窗口）
    /// → 必须报错而不是回「成功」。RAISE(IGNORE) 确定性复现。
    #[tokio::test]
    async fn media_server_save_that_misses_the_row_is_an_error() {
        let state = crate::test_support::app_state().await;
        media_server::add(
            &state.pool,
            "srv-guard",
            "127.0.0.1",
            8080,
            "2026-01-01 00:00:00",
        )
        .await
        .unwrap();
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(
                "CREATE TRIGGER block_ms_update BEFORE UPDATE ON gb_media_server \
                 FOR EACH ROW BEGIN SELECT RAISE(IGNORE); END",
            )
            .execute(p)
        })
        .unwrap();

        let body: MediaServerSaveBody = serde_json::from_value(serde_json::json!({
            "id": "srv-guard",
            "ip": "10.0.0.5",
            "httpPort": 8081
        }))
        .unwrap();
        let err = media_server_save(State(state), JsonOrEnvelope(body))
            .await
            .unwrap_err();
        assert!(
            matches!(err, AppError::Business(_, _)),
            "影响 0 行被当成了成功"
        );
    }
}
