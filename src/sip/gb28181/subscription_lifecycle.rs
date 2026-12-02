// ! SubscriptionLifecycle — 订阅生命周期（订阅发送 + NOTIFY 解析 + Redis + WS）
//!
//! 对应 GB28181 SUBSCRIBE/NOTIFY 机制：
//! 1. 发起订阅（SUBSCRIBE）
//! 2. 接收通知（NOTIFY → 解析 → DB + Redis + WS）
//! 3. 续期（自动发送 SUBSCRIBE 刷新）
//! 4. 取消订阅
//!
//! 支持订阅类型：Catalog / MobilePosition / Alarm

use std::sync::Arc;

use chrono::Utc;
use dashmap::DashMap;

use crate::db::Pool;
use crate::sip::gb28181::SubscriptionType;

/// 已发送的 SUBSCRIBE 会话（管理续期）
#[derive(Debug, Clone)]
pub struct SubscribeSession {
    pub device_id: String,
    pub sub_type: SubscriptionType,
    pub call_id: String,
    /// 到期时间戳（秒）
    pub expires_at: i64,
    /// 续期间隔（秒）：周期过去这么久就该续订
    pub renew_interval: u32,
    /// 本轮订阅的周期（秒）。续订时用它做 Expires —— 而不是「还剩多少秒」。
    pub cycle_secs: u32,
    /// 活跃标记
    pub active: bool,
}

impl SubscribeSession {
    /// 周期只剩 1/3（至少提前 30 秒）就该续订：续订失败还有时间重试。
    ///
    /// 此前是「只剩 30 秒才续」：一次失败订阅就过期，而且 `renew_interval`
    /// 这个字段算出来却没人用。
    pub fn needs_renew(&self) -> bool {
        let now = Utc::now().timestamp();
        let remaining = self.expires_at - now;
        remaining <= i64::from(self.renew_interval) && remaining > 0 && self.active
    }

    pub fn is_expired(&self) -> bool {
        let now = Utc::now().timestamp();
        self.expires_at <= now || !self.active
    }
}

/// SUBSCRIBE 生命周期管理器
pub struct SubscriptionLifecycle {
    /// 按 device_id + sub_type 索引的订阅会话
    sessions: Arc<DashMap<String, SubscribeSession>>,
}

impl SubscriptionLifecycle {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(DashMap::new()),
        }
    }

    /// 注册一个新的 SUBSCRIBE 订阅会话
    pub fn register(
        &self,
        device_id: &str,
        sub_type: SubscriptionType,
        call_id: &str,
        expires_secs: u32,
    ) {
        let key = format!("{}_{}", device_id, sub_type.as_str());
        let renew_interval = (expires_secs / 3).max(30);
        let expires_at = Utc::now().timestamp() + i64::from(expires_secs);
        self.sessions.insert(
            key,
            SubscribeSession {
                device_id: device_id.to_string(),
                sub_type,
                call_id: call_id.to_string(),
                expires_at,
                renew_interval,
                cycle_secs: expires_secs,
                active: true,
            },
        );
        tracing::info!(
            "SUBSCRIBE registered: {} {} expires={}s renew_interval={}s",
            device_id,
            sub_type.as_str(),
            expires_secs,
            renew_interval
        );
    }

    /// 续订成功（或收到带新 Expires 的 NOTIFY）后把到期时间往后推一个周期。
    pub fn renew(&self, device_id: &str, sub_type: SubscriptionType, new_expires_secs: u32) {
        let key = format!("{}_{}", device_id, sub_type.as_str());
        if let Some(mut session) = self.sessions.get_mut(&key) {
            session.expires_at = Utc::now().timestamp() + i64::from(new_expires_secs);
            session.renew_interval = (new_expires_secs / 3).max(30);
            session.cycle_secs = new_expires_secs;
            session.active = true;
            tracing::debug!(
                "SUBSCRIBE renewed: {} {} expires_at={}",
                device_id,
                sub_type.as_str(),
                session.expires_at
            );
        }
    }

    /// 注销订阅
    pub fn unregister(&self, device_id: &str, sub_type: SubscriptionType) {
        let key = format!("{}_{}", device_id, sub_type.as_str());
        if let Some(mut session) = self.sessions.get_mut(&key) {
            session.active = false;
            tracing::info!(
                "SUBSCRIBE unregistered: {} {}",
                device_id,
                sub_type.as_str()
            );
        }
    }

    /// 获取需要续期的订阅列表
    pub fn get_needing_renew(&self) -> Vec<SubscribeSession> {
        self.sessions
            .iter()
            .filter(|r| r.needs_renew())
            .map(|r| r.clone())
            .collect()
    }

    /// 获取设备所有活跃订阅
    pub fn get_for_device(&self, device_id: &str) -> Vec<SubscribeSession> {
        self.sessions
            .iter()
            .filter(|r| r.device_id == device_id && r.active)
            .map(|r| r.clone())
            .collect()
    }

    /// 获取所有活跃订阅数
    pub fn active_count(&self) -> usize {
        self.sessions.iter().filter(|r| r.active).count()
    }

    /// 清理已过期的订阅
    pub fn cleanup_expired(&self) -> Vec<String> {
        let mut removed = Vec::new();
        self.sessions.retain(|key, session| {
            if session.is_expired() {
                removed.push(key.clone());
                return false;
            }
            true
        });
        removed
    }
}

impl Default for SubscriptionLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// NOTIFY 消息处理器
// ---------------------------------------------------------------------------

/// 解析 NOTIFY 消息并分发到正确的处理函数
pub struct NotifyDispatcher {
    pool: Pool,
}

impl NotifyDispatcher {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// 解析 NOTIFY 消息，提取命令类型和数据
    /// 返回 (cmd_type, device_id, xml_body)
    pub fn parse_notify(&self, xml: &str) -> Option<(String, String, String)> {
        use crate::sip::gb28181::XmlParser;
        let cmd_type = XmlParser::get_cmd_type(xml)?;
        let device_id = XmlParser::get_device_id(xml)?;
        Some((cmd_type, device_id, xml.to_string()))
    }

    /// 处理 Catalog NOTIFY → 更新 DB + WS 广播
    pub async fn handle_catalog_notify(&self, xml: &str) -> Result<i32, String> {
        use crate::sip::gb28181::XmlParser;

        let (_sum_num, channels) = XmlParser::parse_catalog_channels(xml);
        let device_id = XmlParser::get_device_id(xml).unwrap_or_default();

        let mut count = 0;
        for ch in &channels {
            crate::sip::gb28181::catalog_sync::persist_catalog_item(&self.pool, &device_id, ch)
                .await
                .map_err(|e| e.to_string())?;
            count += 1;
        }

        tracing::info!(
            "Catalog NOTIFY processed: {} channels from {}",
            count,
            device_id
        );
        Ok(count)
    }

    /// 处理 MobilePosition NOTIFY → 落库 + Redis + WS
    pub async fn handle_position_notify(
        &self,
        xml: &str,
        redis: Option<&redis::aio::ConnectionManager>,
        ws: Option<&crate::handlers::websocket::WsState>,
    ) -> Result<(), String> {
        use crate::db::mobile_position as db_pos;
        use crate::sip::gb28181::XmlParser;

        let device_id = XmlParser::get_device_id(xml).unwrap_or_default();
        let parsed = XmlParser::parse_fields(xml);

        let latitude: Option<f64> = parsed.get("Latitude").and_then(|s| s.parse().ok());
        let longitude: Option<f64> = parsed.get("Longitude").and_then(|s| s.parse().ok());
        let speed: Option<f64> = parsed.get("Speed").and_then(|s| s.parse().ok());
        let direction: Option<i32> = parsed.get("Direction").and_then(|s| s.parse().ok());
        let gps_time = parsed
            .get("Time")
            .cloned()
            .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string());

        if let (Some(lat), Some(lon)) = (latitude, longitude) {
            let record = db_pos::MobilePositionInsert {
                device_id: device_id.clone(),
                channel_id: device_id.clone(),
                longitude: Some(lon),
                latitude: Some(lat),
                speed,
                direction: direction.map(|d| d as f64),
                time: Some(gps_time.clone()),
                device_name: None,
                altitude: None,
                report_source: None,
                create_time: chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            };
            db_pos::insert(&self.pool, &record)
                .await
                .map_err(|e| e.to_string())?;

            // 打通「上报 → 地图可见」：地图/通道列表读的是
            // `gb_device_channel.longitude/latitude`，只写位置表的话地图上永远看不到。
            // 0,0 由该函数内部守卫（不覆盖已有坐标）。
            if let Err(e) = db_pos::sync_channel_coords(&self.pool, &device_id, lon, lat).await {
                tracing::warn!("回写通道坐标失败 device={}: {}", device_id, e);
            }

            // Redis 发布
            if let Some(r) = redis {
                let channel = format!("position:{}", device_id);
                let msg = serde_json::json!({
                    "deviceId": device_id,
                    "latitude": lat,
                    "longitude": lon,
                    "speed": speed,
                    "time": gps_time,
                });
                use redis::AsyncCommands;
                let mut conn = r.clone();
                let _: Result<(), _> = conn.publish::<_, _, ()>(&channel, &msg.to_string()).await;
            }

            // WS 广播
            if let Some(w) = ws {
                w.broadcast(
                    "mobilePosition",
                    serde_json::json!({
                        "deviceId": device_id,
                        "latitude": lat,
                        "longitude": lon,
                        "speed": speed,
                    }),
                )
                .await;
            }
        }

        Ok(())
    }

    /// 处理 Alarm NOTIFY → 落库 + Redis + WS
    #[allow(unused_variables)]
    pub async fn handle_alarm_notify(
        &self,
        xml: &str,
        redis: Option<&redis::aio::ConnectionManager>,
        ws: Option<&crate::handlers::websocket::WsState>,
    ) -> Result<(), String> {
        use crate::db::alarm as db_alarm;
        use crate::sip::gb28181::XmlParser;

        let device_id = XmlParser::get_device_id(xml).unwrap_or_default();
        let parsed = XmlParser::parse_fields(xml);
        let alarm_type = parsed
            .get("AlarmType")
            .cloned()
            .unwrap_or_else(|| "ALARM".to_string());
        let alarm_priority = parsed
            .get("Priority")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let alarm_time = parsed
            .get("AlarmTime")
            .cloned()
            .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string());

        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let record = db_alarm::AlarmInsert {
            device_id: device_id.clone(),
            channel_id: device_id.clone(),
            alarm_type: Some(alarm_type.clone()),
            alarm_priority: Some(alarm_priority.to_string()),
            alarm_time: Some(alarm_time.clone()),
            alarm_method: Some("GB28181".to_string()),
            alarm_description: None,
            longitude: None,
            latitude: None,
            create_time: now,
        };

        db_alarm::insert_alarm(&self.pool, &record)
            .await
            .map_err(|e| e.to_string())?;

        // Phase 2.3: Redis 广播到 alarm:{device_id} 频道
        if let Some(r) = redis {
            use redis::AsyncCommands;
            let channel = format!("alarm:{}", device_id);
            let msg = serde_json::json!({
                "deviceId": device_id,
                "alarmType": alarm_type,
                "priority": alarm_priority,
                "time": alarm_time,
            });
            let mut conn = r.clone();
            let _: Result<(), _> = conn.publish::<_, _, ()>(&channel, &msg.to_string()).await;
        }

        // WS 广播
        if let Some(w) = ws {
            w.broadcast(
                "alarm",
                serde_json::json!({
                    "deviceId": device_id,
                    "alarmType": alarm_type,
                    "priority": alarm_priority,
                    "time": alarm_time,
                }),
            )
            .await;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 端到端：设备上报 MobilePosition NOTIFY 后，
    /// **位置表与通道坐标都要更新** —— 后者是地图/通道列表真正读的字段。
    ///
    /// 回归保护：此前只写 `gb_device_mobile_position`，而地图读
    /// `gb_device_channel.longitude/latitude`，导致「设备在上报、地图上看不到」。
    #[tokio::test]
    async fn position_notify_syncs_channel_coords() {
        use crate::test_support::sqlite_pool_with_schema;
        let pool = sqlite_pool_with_schema().await;
        let dev = "34020000001320128497";
        let ch = "34020000001310000001";

        let ins_dev = pool.sql("INSERT INTO gb_device (device_id, name, on_line) VALUES (?, ?, 1)");
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(&ins_dev).bind(dev).bind("test-dev").execute(p)
        })
        .unwrap();
        let ins_ch = pool.sql(
            "INSERT INTO gb_device_channel (device_id, gb_device_id, name, status, create_time, update_time, data_type, data_device_id) \
             VALUES (?, ?, ?, 'ON', '2026-09-19 00:00:00', '2026-09-19 00:00:00', 0, 0)",
        );
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(&ins_ch)
                .bind(dev)
                .bind(ch)
                .bind("ch1")
                .execute(p)
        })
        .unwrap();

        let xml = format!(
            r#"<?xml version="1.0" encoding="GB2312"?>
<Notify><CmdType>MobilePosition</CmdType><SN>1</SN><DeviceID>{dev}</DeviceID>
<Time>2026-09-19T20:00:00</Time><Longitude>116.397128</Longitude><Latitude>39.916527</Latitude>
<Speed>0</Speed><Direction>0</Direction></Notify>"#
        );
        NotifyDispatcher::new(pool.clone())
            .handle_position_notify(&xml, None, None)
            .await
            .expect("NOTIFY 处理应成功");

        // 1) 位置表有记录
        let cnt_sql = pool.sql("SELECT COUNT(*) FROM gb_device_mobile_position");
        let n: i64 = crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, i64>(&cnt_sql).fetch_one(p)
        })
        .unwrap();
        assert_eq!(n, 1, "位置表应有 1 条");

        // 2) 通道坐标已回写（地图读的就是这两个字段）
        let coord_sql =
            pool.sql("SELECT longitude, latitude FROM gb_device_channel WHERE gb_device_id = ?");
        let (lng, lat): (Option<f64>, Option<f64>) = crate::dispatch!(pool, |p| {
            sqlx::query_as::<_, (Option<f64>, Option<f64>)>(&coord_sql)
                .bind(ch)
                .fetch_one(p)
        })
        .unwrap();
        assert_eq!(lng, Some(116.397128), "通道经度应被回写");
        assert_eq!(lat, Some(39.916527), "通道纬度应被回写");
    }

    /// 守卫：上报里没有经纬度（解析为 0,0）时**不得**覆盖已有正确坐标，
    /// 否则地图上的设备会因为 (0,0) 被判为无效点而消失。
    #[tokio::test]
    async fn position_notify_zero_coords_does_not_overwrite() {
        use crate::test_support::sqlite_pool_with_schema;
        let pool = sqlite_pool_with_schema().await;
        let dev = "34020000001320128497";
        let ch = "34020000001310000001";

        let ins_dev = pool.sql("INSERT INTO gb_device (device_id, name, on_line) VALUES (?, ?, 1)");
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(&ins_dev).bind(dev).bind("test-dev").execute(p)
        })
        .unwrap();
        let ins_ch = pool.sql(
            "INSERT INTO gb_device_channel (device_id, gb_device_id, name, status, longitude, latitude, create_time, update_time, data_type, data_device_id) \
             VALUES (?, ?, ?, 'ON', 116.4, 39.9, '2026-09-19 00:00:00', '2026-09-19 00:00:00', 0, 0)",
        );
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(&ins_ch)
                .bind(dev)
                .bind(ch)
                .bind("ch1")
                .execute(p)
        })
        .unwrap();

        let xml = format!(
            r#"<Notify><CmdType>MobilePosition</CmdType><SN>2</SN><DeviceID>{dev}</DeviceID>
<Time>2026-09-19T20:00:01</Time><Longitude>0</Longitude><Latitude>0</Latitude></Notify>"#
        );
        NotifyDispatcher::new(pool.clone())
            .handle_position_notify(&xml, None, None)
            .await
            .expect("NOTIFY 处理应成功");

        let coord_sql =
            pool.sql("SELECT longitude, latitude FROM gb_device_channel WHERE gb_device_id = ?");
        let (lng, lat): (Option<f64>, Option<f64>) = crate::dispatch!(pool, |p| {
            sqlx::query_as::<_, (Option<f64>, Option<f64>)>(&coord_sql)
                .bind(ch)
                .fetch_one(p)
        })
        .unwrap();
        assert_eq!(lng, Some(116.4), "0,0 上报不得覆盖已有经度");
        assert_eq!(lat, Some(39.9), "0,0 上报不得覆盖已有纬度");
    }

    #[test]
    fn test_subscribe_register_and_renew() {
        let mgr = SubscriptionLifecycle::new();
        mgr.register("dev1", SubscriptionType::Catalog, "call-abc", 300);
        assert_eq!(mgr.active_count(), 1);

        // 续期
        mgr.renew("dev1", SubscriptionType::Catalog, 300);
        assert_eq!(mgr.active_count(), 1);

        // 注销
        mgr.unregister("dev1", SubscriptionType::Catalog);
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn test_needs_renew() {
        let mgr = SubscriptionLifecycle::new();
        mgr.register("dev1", SubscriptionType::Catalog, "call-abc", 300);
        // 新注册的不会需要续期（expires > 30s）
        let needing = mgr.get_needing_renew();
        assert!(needing.is_empty());
    }

    #[test]
    fn test_cleanup_expired() {
        let mgr = SubscriptionLifecycle::new();
        mgr.register("dev1", SubscriptionType::Catalog, "call-abc", 0); // 0s = 立即过期
        assert_eq!(mgr.active_count(), 1);
        std::thread::sleep(Duration::from_millis(10));
        let removed = mgr.cleanup_expired();
        assert_eq!(removed.len(), 1);
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn test_subscribe_session_needs_renew() {
        let session = SubscribeSession {
            device_id: "dev1".to_string(),
            sub_type: SubscriptionType::MobilePosition,
            call_id: "call1".to_string(),
            expires_at: chrono::Utc::now().timestamp() + 10, // 10s 后过期
            renew_interval: 30,
            cycle_secs: 300,
            active: true,
        };
        assert!(session.needs_renew());
        assert!(!session.is_expired());
    }

    /// 周期只剩 1/3 就该续订（3600 秒的订阅在剩 1200 秒时续），而不是等到只剩 30 秒。
    #[test]
    fn a_session_is_renewed_once_a_third_of_its_cycle_remains() {
        let now = chrono::Utc::now().timestamp();
        let session = |remaining: i64, cycle: u32| SubscribeSession {
            device_id: "dev1".to_string(),
            sub_type: SubscriptionType::Alarm,
            call_id: "c".to_string(),
            expires_at: now + remaining,
            renew_interval: (cycle / 3).max(30),
            cycle_secs: cycle,
            active: true,
        };
        assert!(!session(1201, 3600).needs_renew(), "还早");
        assert!(session(1200, 3600).needs_renew(), "只剩三分之一就该续");
        // 周期很短（60 秒）时至少留 30 秒
        assert!(!session(31, 60).needs_renew());
        assert!(session(30, 60).needs_renew());
        assert!(
            !session(0, 60).needs_renew(),
            "已过期的不算「该续」，由清理负责"
        );
        let mut inactive = session(5, 60);
        inactive.active = false;
        assert!(!inactive.needs_renew());
    }

    /// 续订把到期时间往后推一个**完整周期**，并记住新的周期：续订循环据此决定
    /// 下一条 SUBSCRIBE 的 Expires。此前续订后到期时间不动，会话一直停在
    /// 「快到期」，每 30 秒被重发一次。
    #[test]
    fn renewing_pushes_the_expiry_a_whole_cycle_ahead() {
        let mgr = SubscriptionLifecycle::new();
        let registered_at = chrono::Utc::now().timestamp();
        mgr.register("dev1", SubscriptionType::Alarm, "c1", 120);
        std::thread::sleep(Duration::from_millis(1100));
        mgr.renew("dev1", SubscriptionType::Alarm, 3600);
        let after = mgr.get_for_device("dev1")[0].clone();
        // 原本只到 registered_at + 120；续订后至少到「续订那一刻」再往后 3600 秒
        assert!(
            after.expires_at >= registered_at + 3600,
            "到期时间推后了一个完整的新周期：{} vs {}",
            after.expires_at,
            registered_at + 3600
        );
        assert_eq!(after.cycle_secs, 3600);
        assert_eq!(after.renew_interval, 1200);
        assert!(mgr.get_needing_renew().is_empty(), "刚续过的不该再续");
    }

    /// `register` 记下周期，供续订循环取 Expires。
    #[test]
    fn registering_remembers_the_cycle() {
        let mgr = SubscriptionLifecycle::new();
        mgr.register("dev1", SubscriptionType::Alarm, "c1", 900);
        let session = &mgr.get_for_device("dev1")[0];
        assert_eq!((session.cycle_secs, session.renew_interval), (900, 300));
    }
}
