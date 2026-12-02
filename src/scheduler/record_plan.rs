use chrono::{Datelike, Timelike, Utc};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::{Notify, RwLock};

use crate::db::{record_plan, Pool};
use crate::zlm::ZlmClient;

/// 全局唤醒句柄。
///
/// 早期实现在 `link()` 里**同步**触发一次调度，
/// 所以"关联通道"后立刻就开始录像。我们的调度是 60 秒一轮，若不唤醒，
/// 用户关联完通道最长要等一分钟才见效果（且看起来像没生效）。
static WAKE: OnceLock<Arc<Notify>> = OnceLock::new();

fn waker() -> Arc<Notify> {
    WAKE.get_or_init(|| Arc::new(Notify::new())).clone()
}

/// 请求录像计划调度器立刻执行一次 tick（关联/取消关联通道后调用）。
pub fn wake_record_plan_scheduler() {
    waker().notify_one();
}

/// ZLM 说"这条流现在不在"（还没注册/已被关掉）：值得等一会儿重试。
fn is_stream_not_ready_error(e: &anyhow::Error) -> bool {
    let msg = e.to_string().to_ascii_lowercase();
    msg.contains("can not find the stream") || msg.contains("not found")
}

/// ZLM 说"已经在录了"：幂等成功。
fn is_already_recording_error(e: &anyhow::Error) -> bool {
    let msg = e.to_string().to_ascii_lowercase();
    msg.contains("already") || msg.contains("recording")
}

/// 拉起设备流的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveStreamOutcome {
    /// 流已就绪（本次拉起成功，或本来就在）
    Ready(String),
    /// 拉起失败 —— 本次**不录像**
    Failed(String),
    /// 没有注入 SIP 服务端：假定流已存在
    AssumePresent,
}

/// 本轮**是否还应该尝试 startRecord**。
///
/// 设备流没拉起来 ⇒ 这一路根本没有可录的流 ⇒ 不该尝试。
///
/// 修复前：拉起失败只打一条 warn 就继续往下走，于是对着**并不存在**的流做
/// 25 × 800ms ≈ 20s 的重试 —— 日志写着「本次不录像」而实际发了 25 次
/// `startRecord`，排障时被直接误导；而这一轮 tick 也被白白拖住 20s。
fn should_attempt_recording(outcome: &LiveStreamOutcome) -> bool {
    !matches!(outcome, LiveStreamOutcome::Failed(_))
}

/// 处理单个通道：按「拉流结果」决定要不要 `startRecord`。
///
/// `start_record` 是**可注入**的（测试里用它数「到底调了几次」）——
/// 这正是本条缺陷的核心断言点：流没拉起来时，它**一次都不该被调用**。
async fn record_channel<F, Fut>(
    live_stream: LiveStreamOutcome,
    mut start_record: F,
    app: &str,
    stream: &str,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    if !should_attempt_recording(&live_stream) {
        // 本次不录像：流都没拉起来，没有可录的对象
        return Ok(());
    }
    start_record_with_retry_fn(
        &mut start_record,
        25,
        std::time::Duration::from_millis(800),
        app,
        stream,
    )
    .await
}

async fn start_record_with_retry_fn<F, Fut>(
    mut start_record: F,
    attempts: u32,
    interval: std::time::Duration,
    app: &str,
    stream: &str,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let mut last: Option<anyhow::Error> = None;
    for attempt in 1..=attempts.max(1) {
        match start_record().await {
            Ok(()) => return Ok(()),
            Err(e) => {
                if !is_stream_not_ready_error(&e) {
                    return Err(e);
                }
                tracing::debug!(
                    "RecordPlanScheduler: 流尚未在 ZLM 注册（第 {} 次），{:?} 后重试 {}/{}: {}",
                    attempt,
                    interval,
                    app,
                    stream,
                    e
                );
                last = Some(e);
                if attempt < attempts {
                    tokio::time::sleep(interval).await;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("startRecord 失败")))
}

#[derive(Debug, Clone)]
struct ActiveRecording {
    channel_id: i64,
    device_id: String,
    gb_channel_id: String,
    plan_id: i32,
    app: String,
    stream: String,
    media_server_id: String,
    started_at: chrono::DateTime<Utc>,
    /// 所属计划开了「定时截图」：录像进行期间每隔一段时间取一帧存盘
    /// （`server.timed_snapshot_interval_secs`，文件在 `{snapshot_dir}/timed/`）。
    snap: bool,
    /// 下一次该取帧的时刻。启动时就是「现在」—— `startRecord` 已成功说明流
    /// 在 ZLM 里注册好了；抓取失败则只推迟 `SNAPSHOT_RETRY_DELAY` 再试。
    next_snap_at: chrono::DateTime<Utc>,
}

impl ActiveRecording {
    /// 录像刚起来时登记的那一行：`app` 恒为 `rtp`（国标流在 ZLM 里的 app），
    /// 定时截图跟随所属计划的开关，第一帧不用等 —— `startRecord` 已经成功，
    /// 说明流在 ZLM 里注册好了。
    fn started(
        channel: &DueChannel,
        stream: String,
        media_server_id: String,
        at: chrono::DateTime<Utc>,
    ) -> Self {
        Self {
            channel_id: channel.id,
            device_id: channel.device_id.clone(),
            gb_channel_id: channel.gb_channel_id.clone(),
            plan_id: channel.plan_id,
            app: "rtp".to_string(),
            stream,
            media_server_id,
            started_at: at,
            snap: channel.snap,
            next_snap_at: at,
        }
    }
}

/// 本轮命中计划的通道。`gb_device_channel.record_plan_id` 只指向一个计划，
/// 所以同一通道只会在它自己的计划下出现一次。
#[derive(Debug, Clone)]
struct DueChannel {
    /// 通道主键（`gb_device_channel.id`），也是 `active_recordings` 的键
    id: i64,
    device_id: String,
    gb_channel_id: String,
    plan_id: i32,
    media_server_id: Option<String>,
    /// 所属计划是否开了定时截图
    snap: bool,
}

/// 定时截图的两个参数：落在哪个目录、隔多少秒取一帧。
#[derive(Debug, Clone)]
pub struct TimedSnapshotSettings {
    pub dir: std::path::PathBuf,
    pub interval_secs: u64,
}

/// 抓取失败后隔这么久再试（调度器一分钟一轮，实际落在下一轮）。
const SNAPSHOT_RETRY_DELAY_SECS: i64 = 60;

/// 同一轮里最多同时取帧的路数：`getSnap` 在流里没有关键帧时会等到超时
/// （10 秒），路多了不能让它们排成一条长队。
const MAX_CONCURRENT_SNAPSHOTS: usize = 4;

/// 这一路现在该不该取帧。
fn snapshot_due(recording: &ActiveRecording, now: chrono::DateTime<Utc>) -> bool {
    recording.snap && now >= recording.next_snap_at
}

/// 该节点的 RTSP 端口；`gb_media_server` 里没有这一行时用 554 ——
/// 与 `handlers/device_query.rs::media_server_ports` 同一口径。
async fn rtsp_port(pool: &Pool, host: &str) -> u16 {
    const DEFAULT_RTSP: u16 = 554;
    match crate::db::media_server::list_media_servers(pool).await {
        Ok(list) => list
            .into_iter()
            .find(|m| m.ip.as_deref() == Some(host))
            .and_then(|row| row.rtsp_port)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(DEFAULT_RTSP),
        Err(e) => {
            tracing::warn!("读取媒体服务器端口配置失败: {}", e);
            DEFAULT_RTSP
        }
    }
}

pub struct RecordPlanScheduler {
    pool: Pool,
    zlm_client: Option<Arc<ZlmClient>>,
    /// 多节点客户端表（media_server_id → client），优先于默认客户端
    zlm_clients: HashMap<String, Arc<ZlmClient>>,
    active_recordings: Arc<RwLock<HashMap<i64, ActiveRecording>>>,
    /// E1: 可选 StateStore（让 active 录像状态跨节点共享）
    state_store: Option<Arc<crate::state_store::StateStore>>,
    /// SIP 服务端句柄：录像计划必须能**自己拉起设备流**。
    ///
    /// 此前只对"已经存在的流"调 `startRecord`：如果没人正在看这个通道，
    /// ZLM 里根本没有该流，`startRecord` 直接报错（而且日志是 debug 级），
    /// 于是**录像计划永远不会产出文件** —— 而"无人值守也要录"正是它的用途。
    sip_server: Option<Arc<crate::sip::SipServer>>,
    /// 立即执行一次 tick 的唤醒源（见 [`wake_record_plan_scheduler`]）
    tick_now: Arc<Notify>,
    /// 定时截图的目录与间隔；没设置时即使计划开了 `snap` 也不取帧
    timed_snapshots: Option<Arc<TimedSnapshotSettings>>,
}

impl RecordPlanScheduler {
    pub fn new(pool: Pool, zlm_client: Option<Arc<ZlmClient>>) -> Self {
        Self {
            pool,
            zlm_client,
            zlm_clients: HashMap::new(),
            active_recordings: Arc::new(RwLock::new(HashMap::new())),
            state_store: None,
            sip_server: None,
            tick_now: waker(),
            timed_snapshots: None,
        }
    }

    /// 注入定时截图的目录与间隔（`server.snapshot_dir` / `server.timed_snapshot_interval_secs`）。
    pub fn set_timed_snapshots(&mut self, settings: TimedSnapshotSettings) {
        self.timed_snapshots = Some(Arc::new(settings));
    }

    /// 注入 SIP 服务端（用于按需拉起设备流后再录像）。
    pub fn set_sip_server(&mut self, sip: Arc<crate::sip::SipServer>) {
        self.sip_server = Some(sip);
    }

    /// 注入多节点客户端表（media_server_id → client），用于按设备解析 ZLM 节点
    pub fn set_zlm_clients(&mut self, clients: HashMap<String, Arc<ZlmClient>>) {
        self.zlm_clients = clients;
    }

    /// E1: 注入 StateStore
    pub fn set_state_store(&mut self, store: Arc<crate::state_store::StateStore>) {
        self.state_store = Some(store);
    }

    /// 按设备的 media_server_id 解析目标 ZLM 节点。
    /// 'auto'/空/未知 → 默认客户端（返回 media_server_id = "auto"）。
    fn resolve_client(&self, media_server_id: Option<&str>) -> Option<(String, Arc<ZlmClient>)> {
        match media_server_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "auto")
        {
            Some(id) => {
                if let Some(client) = self.zlm_clients.get(id) {
                    return Some((id.to_string(), client.clone()));
                }
                // 指定的节点不在客户端表中 → 退回默认节点
                self.zlm_client
                    .as_ref()
                    .map(|c| ("auto".to_string(), c.clone()))
            }
            None => self
                .zlm_client
                .as_ref()
                .map(|c| ("auto".to_string(), c.clone())),
        }
    }

    /// E1: 返回当前 active 录像数（包含 StateStore 中的）
    pub async fn active_count(&self) -> usize {
        let local = self.active_recordings.read().await.len();
        if let Some(ref store) = self.state_store {
            store.active_recordings_count().max(local)
        } else {
            local
        }
    }

    pub async fn run(&self) {
        tracing::info!("RecordPlanScheduler started");
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        // 错过的 tick **不补发**：默认的 `Burst` 行为会在一轮处理超过 60s 时
        // 立即补发错过的 tick，把「每分钟一轮」退化成连续紧循环。
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = self.tick_now.notified() => {
                    tracing::debug!("RecordPlanScheduler: 收到立即调度请求");
                }
            }
            if let Err(e) = self.tick().await {
                tracing::warn!("RecordPlanScheduler tick error: {}", e);
            }
        }
    }

    async fn tick(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // **必须用本地时间**：计划的 `week_day`/`start`/`stop` 表达的是
        // "本地时间的星期几 / 当天第几分钟"（前端按本地时间生成）。
        // 此前用 `Utc::now()`，在 UTC+8 部署下整条计划会**偏移 8 小时**。
        let now = chrono::Local::now();
        // ISO 口径的星期：周一=1 … 周日=7（`number_from_monday()`）
        let current_weekday = now.weekday().number_from_monday() as i32;
        // 口径是 **当天第几分钟**（0..1439，即 `hour*60 + minute`），
        // 不是秒。早期实现按"当天第几秒"比对，任何计划都不可能命中。
        let current_minutes = now.hour() as i32 * 60 + now.minute() as i32;

        let plans = record_plan::list_paged(&self.pool, 1, 1000, None).await?;

        let mut channels_to_record: Vec<DueChannel> = Vec::new();

        for plan in &plans {
            let items = record_plan::list_items(&self.pool, plan.id as i64).await?;
            if !schedule_matches(&items, current_weekday, current_minutes) {
                continue;
            }
            let snap = plan.snap.unwrap_or(false);

            #[derive(sqlx::FromRow)]
            struct ChannelRow {
                id: i64,
                device_id: Option<String>,
                gb_device_id: Option<String>,
                media_server_id: Option<String>,
            }

            // `c.id` 在 postgres 是 INT4（`serial`），Rust 侧是 i64 —— 必须显式
            // 转成 bigint，否则整个 tick 都会因类型不匹配而失败（云录像计划不落盘）。
            // **按 pool 自己的方言**取 cast（不能用进程级 `bigint_col`：直接构造
            // `Pool::Postgres(..)` 的测试里进程级方言仍是 sqlite，会漏掉 cast）。
            let sql = crate::db::dialect::dialect_sql_for(
                &format!(
                    "SELECT {} AS id, c.device_id, c.gb_device_id, d.media_server_id \
                 FROM gb_device_channel c LEFT JOIN gb_device d ON c.device_id = d.device_id \
                 WHERE c.record_plan_id = ?",
                    crate::db::dialect::bigint_col_for("c.id", self.pool.dialect()),
                ),
                self.pool.dialect(),
            )
            .into_owned();
            let channels: Vec<ChannelRow> = crate::dispatch!(&self.pool, |p| {
                sqlx::query_as(&sql).bind(plan.id).fetch_all(p)
            })?;

            for ch in channels {
                let device_id = ch.device_id.unwrap_or_default();
                let gb_channel_id = ch.gb_device_id.unwrap_or_default();
                if !device_id.is_empty() && !gb_channel_id.is_empty() {
                    channels_to_record.push(DueChannel {
                        id: ch.id,
                        device_id,
                        gb_channel_id,
                        plan_id: plan.id,
                        media_server_id: ch.media_server_id,
                        snap,
                    });
                }
            }
        }

        // 只在持读锁期间做集合差，实际 ZLM 调用放在锁外逐个执行
        let to_start: Vec<DueChannel> = {
            let active = self.active_recordings.read().await;
            channels_to_record
                .iter()
                .filter(|ch| !active.contains_key(&ch.id))
                .cloned()
                .collect()
        };

        // 同一 tick 内的通道**互不依赖** → **并发**处理。
        //
        // 修复前是串行：每个「设备离线」的通道要等 `start_live_stream` 的 15s
        // INVITE 超时，N 个通道就是 N×15s；一轮 tick 超过 60s 间隔后，
        // `tokio::time::interval` 默认的 **Burst** 行为会把错过的 tick 立即补发
        // → 调度器从「每分钟一轮」退化成**连续紧循环**，持续对 ZLM 发起
        // startRecord（每通道 25 次/轮）。
        use futures_util::stream::StreamExt;
        const MAX_CONCURRENT_CHANNELS: usize = 8;
        futures_util::stream::iter(to_start)
            .for_each_concurrent(MAX_CONCURRENT_CHANNELS, |ch| async move {
            let channel_id = ch.id;
            let device_id = ch.device_id.clone();
            let gb_channel_id = ch.gb_channel_id.clone();
            let Some((resolved_ms_id, zlm)) = self.resolve_client(ch.media_server_id.as_deref()) else {
                return;
            };
            let app = "rtp";
            let stream = format!("{}_{}", device_id, gb_channel_id);

            // 先确保设备流存在：没人观看时 ZLM 里没有这个流，直接 startRecord
            // 只会失败（这正是"录像计划永远没有文件"的原因）。
            let live_stream = if let Some(ref sip) = self.sip_server {
                match sip.start_live_stream(&device_id, &gb_channel_id, 15).await {
                    Ok(sid) => {
                        tracing::info!(
                            "RecordPlanScheduler: 已按期拉起设备流 {}（channel={}）",
                            sid,
                            channel_id
                        );
                        LiveStreamOutcome::Ready(sid)
                    }
                    Err(e) => {
                        // **本次不录像**：流没拉起来，这一路根本没有可录的流。
                        // 修复前这里只打一条 warn 就继续往下走，于是对着并不存在
                        // 的流做 25×800ms ≈ 20s 的重试 —— 日志写着「本次不录像」
                        // 而实际发了 25 次 startRecord，排障时被直接误导。
                        // 下一轮 tick 会再试。
                        tracing::warn!(
                            "RecordPlanScheduler: 拉起设备流失败 {}/{}: {}（本次不录像，跳过）",
                            device_id,
                            gb_channel_id,
                            e
                        );
                        LiveStreamOutcome::Failed(e.to_string())
                    }
                }
            } else {
                tracing::debug!(
                    "RecordPlanScheduler: 未注入 SIP 服务端，假定流已存在（{}）",
                    stream
                );
                LiveStreamOutcome::AssumePresent
            };

            // ZLM 注册流是**异步**的：`start_live_stream` 返回时（甚至返回
            // "This stream already exists" 时）流可能还没出现在 ZLM 的流列表里，
            // 此时 `startRecord` 直接回 `can not find the stream`。
            // 此前只调用一次就放弃 —— 于是"录像计划时有时无"：能否录上取决于
            // 设备推流与 startRecord 之间的竞态。这里做有界重试。
            // 25 × 800ms ≈ 20s 的等待窗口：设备推流 + ZLM 注册流在慢设备上
            // 可能超过 8s（实测出现过等满 10 次仍未注册、下一轮 tick 才成功）。
            let mut start_result = record_channel(
                live_stream,
                || zlm.start_record("1", "__defaultVhost__", app, &stream),
                app,
                &stream,
            )
            .await;

            // 已经在录（上一轮 tick 起过、或 ZLM 侧残留）视为成功，避免重复报错
            if let Err(e) = &start_result {
                if is_already_recording_error(e) {
                    tracing::info!(
                        "RecordPlanScheduler: 该流已在录制中，视为成功 {}: {}",
                        stream,
                        e
                    );
                    start_result = Ok(());
                }
            }

            match start_result {
                Ok(_) => {
                    tracing::info!(
                        "RecordPlanScheduler: started MP4 recording for channel {} stream {}/{} (node {})",
                        channel_id, app, stream, resolved_ms_id
                    );
                    let started_at = Utc::now();
                    let recording = ActiveRecording::started(
                        &ch,
                        stream.clone(),
                        resolved_ms_id.clone(),
                        started_at,
                    );
                    self.active_recordings
                        .write()
                        .await
                        .insert(channel_id, recording.clone());

                    // E1: 同步写入 StateStore（跨节点可见）
                    if let Some(ref store) = self.state_store {
                        use crate::state_store::ActiveRecordingState;
                        store.set_active_recording(
                            channel_id,
                            ActiveRecordingState {
                                channel_id: recording.channel_id,
                                device_id: recording.device_id.clone(),
                                gb_channel_id: recording.gb_channel_id.clone(),
                                plan_id: recording.plan_id,
                                app: recording.app.clone(),
                                stream: recording.stream.clone(),
                                media_server_id: recording.media_server_id.clone(),
                                started_at: recording.started_at,
                            },
                        );
                    }
                }
                Err(e) => {
                    // 用 warn：录像没起来是**功能没实现**，不该藏在 debug 里
                    tracing::warn!(
                        "RecordPlanScheduler: 启动录像失败 {}/{}: {}",
                        app,
                        stream,
                        e
                    );
                }
            }
            })
            .await;

        let mut active = self.active_recordings.write().await;
        let mut to_remove = Vec::new();
        for (channel_id, recording) in active.iter() {
            let still_needed = channels_to_record.iter().any(|ch| ch.id == *channel_id);
            if !still_needed {
                // 按启动时解析的节点停止，避免默认节点与实际节点不一致
                if let Some((_, zlm)) = self.resolve_client(Some(&recording.media_server_id)) {
                    let _ = zlm
                        .stop_record("1", "__defaultVhost__", &recording.app, &recording.stream)
                        .await;
                }
                tracing::info!(
                    "RecordPlanScheduler: stopped MP4 recording for channel {} stream {}/{}",
                    channel_id,
                    recording.app,
                    recording.stream
                );
                to_remove.push(*channel_id);
            }
        }
        for cid in to_remove {
            active.remove(&cid);
            // E1: 同步从 StateStore 删除
            if let Some(ref store) = self.state_store {
                store.remove_active_recording(cid);
            }
        }
        // 下面还要拿读锁（收集到期的截图），写锁先放掉
        drop(active);

        // 定时截图：开了 `snap` 的计划，录像进行期间按间隔从流里取一帧。
        // 没注入目录与间隔时不做（计划里的开关照常存库，只是不取帧）。
        if let Some(ref settings) = self.timed_snapshots {
            let dir = settings.dir.clone();
            let interval_secs = settings.interval_secs;
            self.snapshot_pass(Utc::now(), interval_secs, &|recording| {
                let dir = dir.clone();
                async move {
                    let Some((_, zlm)) = self.resolve_client(Some(&recording.media_server_id))
                    else {
                        return Err(anyhow::anyhow!(
                            "节点 {} 不在客户端表中",
                            recording.media_server_id
                        ));
                    };
                    let port = rtsp_port(&self.pool, &zlm.ip).await;
                    let url = format!(
                        "rtsp://{}:{}/{}/{}",
                        zlm.ip, port, recording.app, recording.stream
                    );
                    let bytes = zlm.get_snap(&url, Some(10.0)).await?;
                    // JPEG SOI 校验（与 `capture_snapshot` 同一判断）：ZLM 异常时
                    // 可能回一小段错误页，别把垃圾写进截图目录。
                    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
                        return Err(anyhow::anyhow!("ZLM 返回的不是 JPEG 数据"));
                    }
                    let saved = crate::timed_snapshot::save(
                        &dir,
                        &recording.device_id,
                        &recording.gb_channel_id,
                        chrono::Local::now(),
                        &bytes,
                    )?;
                    tracing::info!(
                        "RecordPlanScheduler: 定时截图 {}（计划 {}）→ {}",
                        recording.stream,
                        recording.plan_id,
                        saved.path.display()
                    );
                    Ok(())
                }
            })
            .await;
        }

        Ok(())
    }

    /// 给到期的录像各取一帧，返回成功的路数。取帧函数是注入的（测试里数
    /// 调用次数）；成功后下一次在 `interval_secs` 之后，失败则在
    /// `SNAPSHOT_RETRY_DELAY_SECS` 之后。
    async fn snapshot_pass<F, Fut>(
        &self,
        now: chrono::DateTime<Utc>,
        interval_secs: u64,
        capture: &F,
    ) -> usize
    where
        F: Fn(ActiveRecording) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        use futures_util::stream::StreamExt;

        let due: Vec<ActiveRecording> = {
            let active = self.active_recordings.read().await;
            active
                .values()
                .filter(|r| snapshot_due(r, now))
                .cloned()
                .collect()
        };
        let captured = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        use std::sync::atomic::Ordering;
        futures_util::stream::iter(due)
            .for_each_concurrent(MAX_CONCURRENT_SNAPSHOTS, |recording| {
                let captured = captured.clone();
                async move {
                    let next = match capture(recording.clone()).await {
                        Ok(()) => {
                            captured.fetch_add(1, Ordering::SeqCst);
                            now + chrono::TimeDelta::seconds(interval_secs as i64)
                        }
                        Err(e) => {
                            tracing::warn!(
                                "RecordPlanScheduler: 定时截图失败 {}（{} 秒后重试）: {}",
                                recording.stream,
                                SNAPSHOT_RETRY_DELAY_SECS,
                                e
                            );
                            now + chrono::TimeDelta::seconds(SNAPSHOT_RETRY_DELAY_SECS)
                        }
                    };
                    // 取帧期间这路录像可能已经停了；停了的不再登记下一次
                    if let Some(active) = self
                        .active_recordings
                        .write()
                        .await
                        .get_mut(&recording.channel_id)
                    {
                        active.next_snap_at = next;
                    }
                }
            })
            .await;
        captured.load(Ordering::SeqCst)
    }
}

/// 判断某个计划条目集合是否覆盖 `(weekday, minutes_of_day)`。
///
/// 判定口径：
///
/// ```sql
/// where wrpi.week_day = #{week} and wrpi.start <= #{index} and stop >= #{index}
/// ```
///
/// * `weekday`：**ISO**，周一=1 … 周日=7（`number_from_monday()`）；
/// * `minutes`：**当天第几分钟**，0..1439（`hour*60 + minute`）；
/// * 区间**闭区间** `[start, stop]`（两端都含），不是秒、也不是半开区间。
///
/// 三个字段缺一不可：`start`/`stop`/`week_day` 任一为 `NULL` 的条目在
/// SQL 里也永远不匹配（`NULL <= x` 为 unknown），这里显式返回 false。
fn schedule_matches(items: &[record_plan::RecordPlanItem], weekday: i32, minutes: i32) -> bool {
    items.iter().any(|item| {
        let (Some(start), Some(stop), Some(day)) = (item.start, item.stop, item.week_day) else {
            return false;
        };
        day == weekday && start <= minutes && minutes <= stop
    })
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    fn item(start: i32, stop: i32, weekday: i32) -> record_plan::RecordPlanItem {
        record_plan::RecordPlanItem {
            id: 1,
            start: Some(start),
            stop: Some(stop),
            week_day: Some(weekday),
            plan_id: Some(1),
            create_time: None,
            update_time: None,
        }
    }

    #[test]
    fn matches_closed_window_in_minutes() {
        // 周二（ISO=2）10:00-11:00 → 600..660 分钟
        let items = vec![item(600, 660, 2)];
        assert!(schedule_matches(&items, 2, 600), "起点 10:00 应包含");
        assert!(schedule_matches(&items, 2, 659), "10:59 应包含");
        assert!(
            schedule_matches(&items, 2, 660),
            "终点 11:00 闭区间应包含（stop >= index）"
        );
        assert!(!schedule_matches(&items, 2, 599), "09:59 不应包含");
        assert!(!schedule_matches(&items, 2, 661));
        // 周几不匹配（周一）
        assert!(!schedule_matches(&items, 1, 600));
    }

    #[test]
    fn seconds_are_not_minutes() {
        // 回归保护：早期实现拿"当天第几秒"去比分钟数，导致 10:00 的计划
        // 只有 00:10 那一瞬间能命中。600 秒 = 00:10 必须**不**匹配 10:00-11:00。
        let items = vec![item(600, 660, 2)];
        assert!(
            !schedule_matches(&items, 2, 600 / 60),
            "10 分钟（600 秒）不是起点"
        );
    }

    #[test]
    fn iso_weekday_monday_is_one() {
        // 周一（ISO=1）全天
        let items = vec![item(0, 1439, 1)];
        assert!(schedule_matches(&items, 1, 0));
        assert!(schedule_matches(&items, 1, 1439));
        // 周日 = 7
        assert!(!schedule_matches(&items, 7, 720));
        // 旧实现用 0..6（num_days_from_monday），周一=0；ISO 口径下 0 不是合法星期
        assert!(!schedule_matches(&items, 0, 720));
    }

    #[test]
    fn multiple_windows_any_match_wins() {
        let items = vec![item(0, 60, 1), item(120, 180, 1)];
        assert!(schedule_matches(&items, 1, 30));
        assert!(!schedule_matches(&items, 1, 90), "两个窗口之间不应匹配");
        assert!(schedule_matches(&items, 1, 120));
    }

    #[test]
    fn missing_fields_never_match() {
        let mut it = item(0, 1439, 1);
        it.week_day = None;
        assert!(
            !schedule_matches(&[it], 1, 100),
            "缺 week_day 不匹配任何一天"
        );

        let mut it = item(0, 1439, 1);
        it.start = None;
        assert!(!schedule_matches(&[it], 1, 100), "缺 start 不匹配");

        let mut it = item(0, 1439, 1);
        it.stop = None;
        assert!(!schedule_matches(&[it], 1, 100), "缺 stop 不匹配");
    }

    #[test]
    fn full_day_window_covers_every_minute() {
        let items = vec![item(0, 1439, 3)];
        for m in [0, 1, 719, 1438, 1439] {
            assert!(schedule_matches(&items, 3, m), "第 {m} 分钟应命中全天窗");
        }
    }
}

#[cfg(test)]
mod start_record_retry_tests {
    use super::{is_already_recording_error, is_stream_not_ready_error};
    use std::collections::VecDeque;
    use std::time::Duration;

    /// "流还没注册"才值得重试；其它错误（参数错、权限错）必须立即失败，
    /// 否则会把真正的故障掩盖成 8 秒的重试。
    #[test]
    fn only_stream_not_ready_is_retryable() {
        assert!(is_stream_not_ready_error(&anyhow::anyhow!(
            "ZLM error: can not find the stream"
        )));
        assert!(is_stream_not_ready_error(&anyhow::anyhow!(
            "stream not found"
        )));
        assert!(!is_stream_not_ready_error(&anyhow::anyhow!(
            "ZLM error: -300 Required parameter missed: \"port\""
        )));
        assert!(!is_stream_not_ready_error(&anyhow::anyhow!(
            "connection refused"
        )));
    }

    /// "已经在录"要当成功，避免每轮 tick 都报错。
    #[test]
    fn already_recording_is_idempotent_success() {
        assert!(is_already_recording_error(&anyhow::anyhow!(
            "ZLM error: record already started"
        )));
        assert!(!is_already_recording_error(&anyhow::anyhow!(
            "ZLM error: can not find the stream"
        )));
    }

    #[tokio::test]
    async fn retry_waits_only_for_missing_stream_then_succeeds() {
        let mut results = VecDeque::from(vec![
            Err(anyhow::anyhow!("ZLM error: can not find the stream")),
            Ok(()),
        ]);
        let mut calls = 0;
        let result = super::start_record_with_retry_fn(
            || {
                calls += 1;
                std::future::ready(results.pop_front().expect("unexpected retry"))
            },
            25,
            Duration::ZERO,
            "live",
            "test-stream",
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn retry_stops_after_budget_or_non_retryable_error() {
        let mut missing_calls = 0;
        let missing = super::start_record_with_retry_fn(
            || {
                missing_calls += 1;
                std::future::ready(Err(anyhow::anyhow!("stream not found")))
            },
            3,
            Duration::ZERO,
            "live",
            "test-stream",
        )
        .await;
        assert!(missing.is_err());
        assert_eq!(missing_calls, 3);

        let mut fatal_calls = 0;
        let fatal = super::start_record_with_retry_fn(
            || {
                fatal_calls += 1;
                std::future::ready(Err(anyhow::anyhow!("connection refused")))
            },
            25,
            Duration::ZERO,
            "live",
            "test-stream",
        )
        .await;
        assert!(fatal.is_err());
        assert_eq!(fatal_calls, 1);
    }
}

#[cfg(test)]
mod recording_gate_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn counting_start_record(
        calls: Arc<AtomicUsize>,
        fail_until: Option<usize>,
    ) -> impl FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>
    {
        move || {
            let c = calls.clone();
            Box::pin(async move {
                let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                match fail_until {
                    Some(limit) if n < limit => Err(anyhow::anyhow!("can not find the stream")),
                    _ => Ok(()),
                }
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>
        }
    }

    /// **回归**：设备流**没拉起来**时，本轮**一次都不该**调用 `startRecord`。
    ///
    /// 修复前：拉起失败只打一条 warn 就继续往下走，于是对着**并不存在**的流做
    /// 25 × 800ms ≈ 20s 的重试 —— 日志写着「本次不录像」而实际发了 25 次
    /// `startRecord`，排障时被直接误导；这一轮 tick 也被白白拖住 20s。
    #[tokio::test]
    async fn failed_live_stream_never_calls_start_record() {
        let calls = Arc::new(AtomicUsize::new(0));
        let r = record_channel(
            LiveStreamOutcome::Failed("Device 34020000001320000001 not registered".into()),
            counting_start_record(calls.clone(), None),
            "rtp",
            "dev_ch",
        )
        .await;
        assert!(r.is_ok());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "流没拉起来时不得调用 startRecord（此前会重试 25 次 ≈ 20s）"
        );
    }

    /// **对照**：流已就绪时必须正常调用 —— 不能把功能改没了。
    #[tokio::test]
    async fn ready_live_stream_calls_start_record() {
        for outcome in [
            LiveStreamOutcome::Ready("sid".into()),
            LiveStreamOutcome::AssumePresent,
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let r = record_channel(
                outcome.clone(),
                counting_start_record(calls.clone(), None),
                "rtp",
                "dev_ch",
            )
            .await;
            assert!(r.is_ok());
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "{outcome:?} 时应调用一次 startRecord"
            );
        }
    }

    /// **回归**：「流还没在 ZLM 注册」的错误**仍然要重试**。
    ///
    /// 这是 B2 修过的「设备推流与 startRecord 之间的竞态」—— ZLM 注册流是
    /// 异步的。B42 的修复**不得**把它误伤。
    #[tokio::test]
    async fn stream_not_ready_still_retries() {
        let calls = Arc::new(AtomicUsize::new(0));
        let r = record_channel(
            LiveStreamOutcome::Ready("sid".into()),
            counting_start_record(calls.clone(), Some(3)),
            "rtp",
            "dev_ch",
        )
        .await;
        assert!(r.is_ok(), "第 3 次成功，整体应 Ok");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "「流还没注册」必须继续重试（B2 的修复不能被误伤）"
        );
    }
}

#[cfg(test)]
mod timed_snapshot_tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn scheduler() -> RecordPlanScheduler {
        RecordPlanScheduler::new(
            Pool::Sqlite(sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap()),
            None,
        )
    }

    fn utc(secs: i64) -> chrono::DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }

    fn recording(
        channel_id: i64,
        snap: bool,
        next_snap_at: chrono::DateTime<Utc>,
    ) -> ActiveRecording {
        ActiveRecording {
            channel_id,
            device_id: format!("3402000000132000000{channel_id:02}"),
            gb_channel_id: format!("3402000000131000000{channel_id:02}"),
            plan_id: 7,
            app: "rtp".into(),
            stream: format!("dev{channel_id}_ch{channel_id}"),
            media_server_id: "auto".into(),
            started_at: next_snap_at,
            snap,
            next_snap_at,
        }
    }

    /// 取帧函数：数调用次数；`fail` 为真时模拟 ZLM 没等到关键帧。
    fn counting(
        calls: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    ) -> impl Fn(ActiveRecording) -> std::future::Ready<anyhow::Result<()>> {
        move |_recording| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if fail.load(Ordering::SeqCst) {
                Err(anyhow::anyhow!("no keyframe"))
            } else {
                Ok(())
            })
        }
    }

    async fn insert(scheduler: &RecordPlanScheduler, recording: ActiveRecording) {
        scheduler
            .active_recordings
            .write()
            .await
            .insert(recording.channel_id, recording);
    }

    async fn next_snap_at(
        scheduler: &RecordPlanScheduler,
        channel_id: i64,
    ) -> Option<chrono::DateTime<Utc>> {
        scheduler
            .active_recordings
            .read()
            .await
            .get(&channel_id)
            .map(|r| r.next_snap_at)
    }

    /// **回归**：`snap` 开关此前只存库、没人读 —— 开关关着的计划永远不该取帧。
    #[tokio::test]
    async fn a_recording_without_snap_is_never_captured() {
        let scheduler = scheduler();
        insert(
            &scheduler,
            recording(1, false, utc(0) - chrono::TimeDelta::hours(3)),
        )
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = scheduler
            .snapshot_pass(
                utc(10_000),
                300,
                &counting(calls.clone(), Arc::new(AtomicBool::new(false))),
            )
            .await;
        assert_eq!((captured, calls.load(Ordering::SeqCst)), (0, 0));
    }

    /// 开了 `snap` 且到期的录像取一帧，下一帧在**配置的间隔**之后 ——
    /// 期间再调度也不重复（间隔用 120 而不是默认值，钉住用的是传进来的那个）。
    #[tokio::test]
    async fn a_due_recording_is_captured_once_per_interval() {
        let scheduler = scheduler();
        insert(&scheduler, recording(1, true, utc(9_999))).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let capture = counting(calls.clone(), Arc::new(AtomicBool::new(false)));

        assert_eq!(scheduler.snapshot_pass(utc(10_000), 120, &capture).await, 1);
        assert_eq!(next_snap_at(&scheduler, 1).await, Some(utc(10_120)));
        assert_eq!(scheduler.snapshot_pass(utc(10_119), 120, &capture).await, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "间隔之内不重复取");
        assert_eq!(scheduler.snapshot_pass(utc(10_120), 120, &capture).await, 1);
        assert_eq!(next_snap_at(&scheduler, 1).await, Some(utc(10_240)));
    }

    fn due_channel(snap: bool) -> DueChannel {
        DueChannel {
            id: 11,
            device_id: "34020000001320000001".into(),
            gb_channel_id: "34020000001310000001".into(),
            plan_id: 7,
            media_server_id: None,
            snap,
        }
    }

    /// 计划里的开关要一路带到活动录像上：这是「调度器读 snap」的接缝。
    #[test]
    fn a_started_recording_follows_its_plan_and_is_due_at_once() {
        let at = utc(5_000);
        let on = ActiveRecording::started(&due_channel(true), "dev_ch".into(), "auto".into(), at);
        assert!(on.snap, "计划开了截图");
        assert!(snapshot_due(&on, at), "录像一起来就该取第一帧");
        assert_eq!((on.channel_id, on.plan_id, on.app.as_str()), (11, 7, "rtp"));

        let off = ActiveRecording::started(&due_channel(false), "dev_ch".into(), "auto".into(), at);
        assert!(!off.snap, "计划没开截图");
        assert!(!snapshot_due(&off, at + chrono::TimeDelta::hours(5)));
    }

    #[tokio::test]
    async fn a_recording_that_is_not_yet_due_is_left_alone() {
        let scheduler = scheduler();
        insert(&scheduler, recording(1, true, utc(10_001))).await;
        let calls = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            scheduler
                .snapshot_pass(
                    utc(10_000),
                    300,
                    &counting(calls.clone(), Arc::new(AtomicBool::new(false)))
                )
                .await,
            0
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// ZLM 没等到关键帧不算录像失败：下一分钟再试，成功后才回到正常间隔。
    #[tokio::test]
    async fn a_failed_capture_is_retried_after_the_retry_delay() {
        let scheduler = scheduler();
        insert(&scheduler, recording(1, true, utc(9_999))).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(true));
        let capture = counting(calls.clone(), fail.clone());

        assert_eq!(scheduler.snapshot_pass(utc(10_000), 300, &capture).await, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "取过一次");
        assert_eq!(
            next_snap_at(&scheduler, 1).await,
            Some(utc(10_060)),
            "一分钟后再试"
        );
        assert_eq!(scheduler.snapshot_pass(utc(10_059), 300, &capture).await, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        fail.store(false, Ordering::SeqCst);
        assert_eq!(scheduler.snapshot_pass(utc(10_060), 300, &capture).await, 1);
        assert_eq!(
            next_snap_at(&scheduler, 1).await,
            Some(utc(10_360)),
            "成功后回到正常间隔"
        );
    }

    /// 取帧期间计划时段结束、录像被停掉：不能再把它「登记」回活动表。
    #[tokio::test]
    async fn a_recording_stopped_during_capture_is_not_rescheduled() {
        let scheduler = scheduler();
        insert(&scheduler, recording(1, true, utc(9_999))).await;
        let stopped = scheduler.active_recordings.clone();
        let captured = scheduler
            .snapshot_pass(utc(10_000), 300, &move |_recording| {
                let stopped = stopped.clone();
                async move {
                    stopped.write().await.remove(&1);
                    Ok(())
                }
            })
            .await;
        assert_eq!(captured, 1);
        assert!(
            next_snap_at(&scheduler, 1).await.is_none(),
            "停掉的录像不该回到活动表"
        );
    }

    #[tokio::test]
    async fn every_due_recording_is_captured() {
        let scheduler = scheduler();
        for (id, snap, due_at) in [
            (1, true, 9_000),
            (2, true, 10_000),
            (3, false, 9_000),
            (4, true, 10_001),
        ] {
            insert(&scheduler, recording(id, snap, utc(due_at))).await;
        }
        let calls = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            scheduler
                .snapshot_pass(
                    utc(10_000),
                    300,
                    &counting(calls.clone(), Arc::new(AtomicBool::new(false)))
                )
                .await,
            2,
            "到期的两路；没开 snap 的和还没到期的都不取"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// 库里查不到节点（或查询失败）时退回 554，不让截图因为端口配置缺失而整条失败。
    #[tokio::test]
    async fn an_unknown_node_falls_back_to_the_default_rtsp_port() {
        let pool = Pool::Sqlite(sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap());
        assert_eq!(rtsp_port(&pool, "192.168.1.10").await, 554);
    }
}
