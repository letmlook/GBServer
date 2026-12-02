-- GBServer SQLite schema (Phase 1: 核心 6 表最小集合)
-- 与 PostgreSQL/MySQL schema 字段保持一致，类型按 SQLite 方言转换：
--   serial/bigserial   → INTEGER PRIMARY KEY AUTOINCREMENT
--   character varying  → VARCHAR / TEXT
--   bool               → INTEGER (0/1)
--   double precision   → REAL
--   int8               → INTEGER
--   text               → TEXT
-- 不支持 COMMENT ON COLUMN，注释以行内 -- 形式提供。
-- 备注：SQLite 不支持 PG 原生分区表，position_history 等时序表在应用层分表。

-- ============================================
-- 1. gb_device — 国标设备基础信息
-- ============================================
CREATE TABLE IF NOT EXISTS gb_device
(
    id                                  INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id                           VARCHAR(50)  NOT NULL,
    name                                VARCHAR(255),
    manufacturer                        VARCHAR(255),
    model                               VARCHAR(255),
    firmware                            VARCHAR(255),
    transport                           VARCHAR(50),
    stream_mode                         VARCHAR(50),
    on_line                             INTEGER     DEFAULT 0,
    register_time                       VARCHAR(50),
    keepalive_time                      VARCHAR(50),
    ip                                  VARCHAR(50),
    create_time                         VARCHAR(50),
    update_time                         VARCHAR(50),
    port                                INTEGER,
    expires                             INTEGER,
    subscribe_cycle_for_catalog         INTEGER     DEFAULT 0,
    subscribe_cycle_for_mobile_position INTEGER     DEFAULT 0,
    mobile_position_submission_interval INTEGER     DEFAULT 5,
    subscribe_cycle_for_alarm           INTEGER     DEFAULT 0,
    host_address                        VARCHAR(50),
    charset                             VARCHAR(50),
    ssrc_check                          INTEGER     DEFAULT 0,
    geo_coord_sys                       VARCHAR(50),
    media_server_id                     VARCHAR(50) DEFAULT 'auto',
    custom_name                         VARCHAR(255),
    sdp_ip                              VARCHAR(50),
    local_ip                            VARCHAR(50),
    password                            VARCHAR(255),
    as_message_channel                  INTEGER     DEFAULT 0,
    heart_beat_interval                 INTEGER,
    heart_beat_count                    INTEGER,
    position_capability                 INTEGER,
    broadcast_push_after_ack            INTEGER     DEFAULT 0,
    server_id                           VARCHAR(50),
    channel_count                       INTEGER     DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_device_device ON gb_device(device_id);

-- ============================================
-- 2. gb_device_channel — 设备通道
-- ============================================
CREATE TABLE IF NOT EXISTS gb_device_channel
(
    id                           INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id                    VARCHAR(50),
    name                         VARCHAR(255),
    manufacturer                 VARCHAR(50),
    model                        VARCHAR(50),
    owner                        VARCHAR(50),
    civil_code                   VARCHAR(50),
    block                        VARCHAR(50),
    address                      VARCHAR(50),
    parental                     INTEGER,
    parent_id                    VARCHAR(50),
    safety_way                   INTEGER,
    register_way                 INTEGER,
    cert_num                     VARCHAR(50),
    certifiable                  INTEGER,
    err_code                     INTEGER,
    end_time                     VARCHAR(50),
    secrecy                      INTEGER,
    ip_address                   VARCHAR(50),
    port                         INTEGER,
    password                     VARCHAR(255),
    status                       VARCHAR(50),
    longitude                    REAL,
    latitude                     REAL,
    ptz_type                     INTEGER,
    position_type                INTEGER,
    room_type                    INTEGER,
    use_type                     INTEGER,
    supply_light_type            INTEGER,
    direction_type               INTEGER,
    resolution                   VARCHAR(255),
    business_group_id            VARCHAR(255),
    download_speed               VARCHAR(255),
    svc_space_support_mod        INTEGER,
    svc_time_support_mode        INTEGER,
    create_time                  VARCHAR(50) NOT NULL,
    update_time                  VARCHAR(50) NOT NULL,
    sub_count                    INTEGER,
    stream_id                    VARCHAR(255),
    has_audio                    INTEGER     DEFAULT 0,
    gps_time                     VARCHAR(50),
    stream_identification        VARCHAR(50),
    custom_name                  VARCHAR(255),
    channel_type                 INTEGER     DEFAULT 0 NOT NULL,
    map_level                    INTEGER     DEFAULT 0,
    gb_device_id                 VARCHAR(50),
    gb_name                      VARCHAR(255),
    gb_manufacturer              VARCHAR(255),
    gb_model                     VARCHAR(255),
    gb_owner                     VARCHAR(255),
    gb_civil_code                VARCHAR(255),
    gb_block                     VARCHAR(255),
    gb_address                   VARCHAR(255),
    gb_parental                  INTEGER,
    point_type                   INTEGER,
    install_time                 TEXT,
    contact_info                 TEXT,
    record_save_days             INTEGER,
    gb_parent_id                 VARCHAR(255),
    gb_safety_way                INTEGER,
    gb_register_way              INTEGER,
    gb_cert_num                  VARCHAR(50),
    gb_certifiable               INTEGER,
    gb_err_code                  INTEGER,
    gb_end_time                  VARCHAR(50),
    gb_secrecy                   INTEGER,
    gb_ip_address                VARCHAR(50),
    gb_port                      INTEGER,
    gb_password                  VARCHAR(50),
    gb_status                    VARCHAR(50),
    gb_longitude                 REAL,
    gb_latitude                  REAL,
    gb_business_group_id         VARCHAR(50),
    gb_ptz_type                  INTEGER,
    gb_position_type             INTEGER,
    gb_room_type                 INTEGER,
    gb_use_type                  INTEGER,
    gb_supply_light_type         INTEGER,
    gb_direction_type            INTEGER,
    gb_resolution                VARCHAR(255),
    gb_download_speed            VARCHAR(255),
    gb_svc_space_support_mod     INTEGER,
    gb_svc_time_support_mode     INTEGER,
    record_plan_id               INTEGER,
    data_type                    INTEGER     NOT NULL,
    data_device_id               INTEGER     NOT NULL,
    gps_speed                    REAL,
    gps_altitude                 REAL,
    gps_direction                REAL,
    enable_broadcast             INTEGER     DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_gb_unique_channel ON gb_device_channel(gb_device_id);
CREATE INDEX IF NOT EXISTS idx_data_type ON gb_device_channel(data_type);
CREATE INDEX IF NOT EXISTS idx_data_device_id ON gb_device_channel(data_device_id);

-- ============================================
-- 3. gb_user — 平台用户
-- ============================================
CREATE TABLE IF NOT EXISTS gb_user
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    username    VARCHAR(255),
    password    VARCHAR(255),
    role_id     INTEGER,
    create_time VARCHAR(50),
    update_time VARCHAR(50),
    push_key    VARCHAR(50)
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_user_username ON gb_user(username);

-- ============================================
-- 4. gb_user_role — 角色
-- ============================================
CREATE TABLE IF NOT EXISTS gb_user_role
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        VARCHAR(50),
    authority   VARCHAR(50),
    create_time VARCHAR(50),
    update_time VARCHAR(50)
);

-- ============================================
-- 5. gb_media_server — 媒体服务器节点（ZLM）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_media_server
(
    id                  VARCHAR(255) PRIMARY KEY,
    ip                  VARCHAR(50),
    hook_ip             VARCHAR(50),
    sdp_ip              VARCHAR(50),
    stream_ip           VARCHAR(50),
    http_port           INTEGER,
    http_ssl_port       INTEGER,
    rtmp_port           INTEGER,
    rtmp_ssl_port       INTEGER,
    rtp_proxy_port      INTEGER,
    rtsp_port           INTEGER,
    rtsp_ssl_port       INTEGER,
    flv_port            INTEGER,
    flv_ssl_port        INTEGER,
    mp4_port            INTEGER,
    mp4_ssl_port        INTEGER,
    ws_flv_port         INTEGER,
    ws_flv_ssl_port     INTEGER,
    jtt_proxy_port      INTEGER,
    auto_config         INTEGER     DEFAULT 0,
    secret              VARCHAR(50),
    type                VARCHAR(50) DEFAULT 'zlm',
    rtp_enable          INTEGER     DEFAULT 0,
    rtp_port_range      VARCHAR(50),
    send_rtp_port_range VARCHAR(50),
    rtc_extern_ip VARCHAR(100),
    record_assist_port  INTEGER,
    default_server      INTEGER     DEFAULT 0,
    -- 是否参与选路（0 = 暂时下线，不接收新流；健康检查仍继续）
    enabled             INTEGER     DEFAULT 1,
    create_time         VARCHAR(50),
    update_time         VARCHAR(50),
    hook_alive_interval INTEGER,
    record_path         VARCHAR(255),
    record_day          INTEGER     DEFAULT 7,
    transcode_suffix    VARCHAR(255),
    server_id           VARCHAR(50),
    -- Phase 4.4: 节点健康状态（1=online, 0=offline）
    status              INTEGER     DEFAULT 1,
    -- Phase 4.4: 最后 keepalive 时间（RFC3339）
    last_keepalive_time VARCHAR(50),
    -- Phase 4 follow-up: keepalive_grace_count 连续丢失计数
    consecutive_misses  INTEGER     DEFAULT 0,
    -- Phase 4 follow-up: 累计流量字节
    total_bytes         BIGINT      DEFAULT 0,
    -- Phase 4 follow-up: 当前活动流数
    active_stream_count INTEGER     DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_media_server_unique_ip_http_port
    ON gb_media_server(ip, http_port, server_id);

-- ============================================
-- 5b. gb_media_server_white_list — 媒体服务器 IP 白名单（Phase 4.2）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_media_server_white_list
(
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    media_server_id VARCHAR(255) NOT NULL,
    cidr            VARCHAR(50)  NOT NULL,
    create_time     VARCHAR(50)
);
CREATE INDEX IF NOT EXISTS idx_media_server_white_list_server_id
    ON gb_media_server_white_list(media_server_id);

-- ============================================
-- 6. gb_stream_proxy — 拉流代理 / 转推配置
-- ============================================
CREATE TABLE IF NOT EXISTS gb_stream_proxy
(
    id                         INTEGER PRIMARY KEY AUTOINCREMENT,
    type                       VARCHAR(50),
    app                        VARCHAR(255),
    stream                     VARCHAR(255),
    src_url                    VARCHAR(255),
    timeout                    INTEGER,
    ffmpeg_cmd_key             VARCHAR(255),
    rtsp_type                  VARCHAR(50),
    media_server_id            VARCHAR(50),
    enable_audio               INTEGER DEFAULT 0,
    enable_mp4                 INTEGER DEFAULT 0,
    pulling                    INTEGER DEFAULT 0,
    enable                     INTEGER DEFAULT 0,
    create_time                VARCHAR(50),
    name                       VARCHAR(255),
    update_time                VARCHAR(50),
    stream_key                 VARCHAR(255),
    server_id                  VARCHAR(50),
    enable_disable_none_reader INTEGER DEFAULT 0,
    relates_media_server_id    VARCHAR(50),
    stream_status              TEXT        DEFAULT 'ready'
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_stream_proxy_app_stream ON gb_stream_proxy(app, stream);

-- ============================================
-- 7. gb_stream_push — 推流会话记录（Batch B 缺表修复）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_stream_push
(
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    app                VARCHAR(255),
    stream             VARCHAR(255),
    create_time        VARCHAR(50),
    media_server_id    VARCHAR(50),
    server_id          VARCHAR(50),
    push_time          VARCHAR(50),
    status             INTEGER     DEFAULT 0,
    update_time        VARCHAR(50),
    pushing            INTEGER     DEFAULT 0,
    self               INTEGER     DEFAULT 0,
    start_offline_push INTEGER     DEFAULT 1,
    stream_status      TEXT        DEFAULT 'ready',
    gb_device_id       VARCHAR(50),
    gb_channel_id      VARCHAR(50)
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_stream_push_app_stream ON gb_stream_push(app, stream);

-- ============================================
-- 8. gb_user_api_key — API Key
-- ============================================
CREATE TABLE IF NOT EXISTS gb_user_api_key
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id     INTEGER,
    app         VARCHAR(255),
    api_key     TEXT,
    expired_at  INTEGER,
    remark      VARCHAR(255),
    enable      INTEGER     DEFAULT 1,
    create_time VARCHAR(50),
    update_time VARCHAR(50)
);

-- ============================================
-- 9. gb_platform — 上级国标平台注册信息
-- ============================================
CREATE TABLE IF NOT EXISTS gb_platform
(
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    enable                INTEGER     DEFAULT 0,
    name                  VARCHAR(255),
    server_gb_id          VARCHAR(50),
    server_gb_domain      VARCHAR(50),
    server_ip             VARCHAR(50),
    server_port           INTEGER,
    device_gb_id          VARCHAR(50),
    device_ip             VARCHAR(50),
    device_port           VARCHAR(50),
    username              VARCHAR(255),
    password              VARCHAR(50),
    expires               VARCHAR(50),
    keep_timeout          VARCHAR(50),
    transport             VARCHAR(50),
    civil_code            VARCHAR(50),
    manufacturer          VARCHAR(255),
    model                 VARCHAR(255),
    address               VARCHAR(255),
    character_set         VARCHAR(50),
    ptz                   INTEGER     DEFAULT 0,
    rtcp                  INTEGER     DEFAULT 0,
    status                INTEGER     DEFAULT 0,
    catalog_group         INTEGER,
    register_way          INTEGER,
    secrecy               INTEGER,
    create_time           VARCHAR(50),
    update_time           VARCHAR(50),
    as_message_channel    INTEGER     DEFAULT 0,
    catalog_with_platform INTEGER     DEFAULT 1,
    catalog_with_group    INTEGER     DEFAULT 1,
    catalog_with_region   INTEGER     DEFAULT 1,
    auto_push_channel     INTEGER     DEFAULT 1,
    send_stream_ip        VARCHAR(50),
    server_id             VARCHAR(50)
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_platform_unique_server_gb_id ON gb_platform(server_gb_id);

-- ============================================
-- 9b. gb_platform_channel — 国标平台下发的通道映射关系
-- （此前 SQLite 脚本缺失，导致 sqlite feature 下级联通道共享报表不存在；
--   已有旧库由 lib.rs 的 ensure_sqlite_upgrade_tables 启动时幂等补建）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_platform_channel
(
    id                           INTEGER PRIMARY KEY AUTOINCREMENT, -- 主键ID
    platform_id                  INTEGER,                           -- 平台ID
    device_channel_id            INTEGER,                           -- 本地通道表主键
    custom_device_id             VARCHAR(50),                       -- 自定义国标编码
    custom_name                  VARCHAR(255),                      -- 自定义名称
    custom_manufacturer          VARCHAR(50),
    custom_model                 VARCHAR(50),
    custom_owner                 VARCHAR(50),
    custom_civil_code            VARCHAR(50),
    custom_block                 VARCHAR(50),
    custom_address               VARCHAR(50),
    custom_parental              INTEGER,
    custom_parent_id             VARCHAR(50),
    custom_safety_way            INTEGER,
    custom_register_way          INTEGER,
    custom_cert_num              VARCHAR(50),
    custom_certifiable           INTEGER,
    custom_err_code              INTEGER,
    custom_end_time              VARCHAR(50),
    custom_secrecy               INTEGER,
    custom_ip_address            VARCHAR(50),
    custom_port                  INTEGER,
    custom_password              VARCHAR(255),
    custom_status                VARCHAR(50),
    custom_longitude             REAL,
    custom_latitude              REAL,
    custom_ptz_type              INTEGER,
    custom_position_type         INTEGER,
    custom_room_type             INTEGER,
    custom_use_type              INTEGER,
    custom_supply_light_type     INTEGER,
    custom_direction_type        INTEGER,
    custom_resolution            VARCHAR(255),
    custom_business_group_id     VARCHAR(255),
    custom_download_speed        VARCHAR(255),
    custom_svc_space_support_mod INTEGER,
    custom_svc_time_support_mode INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_platform_gb_channel_platform_device
    ON gb_platform_channel (platform_id, device_channel_id);
CREATE UNIQUE INDEX IF NOT EXISTS uk_platform_gb_channel_custom_device
    ON gb_platform_channel (custom_device_id);

-- ============================================
-- 9c. gb_platform_group — 平台与分组（行政区划/组织）关系
-- ============================================
CREATE TABLE IF NOT EXISTS gb_platform_group
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT, -- 主键ID
    platform_id INTEGER,                           -- 平台ID
    group_id    INTEGER                            -- 分组ID
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_gb_platform_group_platform_id_group_id
    ON gb_platform_group (platform_id, group_id);

-- ============================================
-- 9d. gb_platform_region — 平台与区域关系
-- ============================================
CREATE TABLE IF NOT EXISTS gb_platform_region
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT, -- 主键ID
    platform_id INTEGER,                           -- 平台ID
    region_id   INTEGER                            -- 区域ID
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_gb_platform_region_platform_id_region_id
    ON gb_platform_region (platform_id, region_id);

-- 平台目录（2026-09-12 新增：catalog_add/edit 一直在写这张表但此前不存在）
CREATE TABLE IF NOT EXISTS gb_platform_catalog
(
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    gb_id          VARCHAR(20),
    name           VARCHAR(255),
    parent         VARCHAR(255),
    civil_code     VARCHAR(50),
    business_group VARCHAR(255),
    platform_id    INTEGER,
    create_time    VARCHAR(50),
    update_time    VARCHAR(50)
);
CREATE INDEX IF NOT EXISTS idx_platform_catalog_platform ON gb_platform_catalog (platform_id);
CREATE UNIQUE INDEX IF NOT EXISTS uk_platform_catalog_gb_id ON gb_platform_catalog (platform_id, gb_id);

-- 系统日志（2026-09-12 新增：log_list 一直在查这张表但它从未被创建，
-- 配合被吞掉的错误 -> GET /api/log/list 永远返回空列表）
CREATE TABLE IF NOT EXISTS gb_log
(
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    time    VARCHAR(50)  NOT NULL,
    level   VARCHAR(16)  NOT NULL,
    logger  VARCHAR(255),
    thread  VARCHAR(64),
    message TEXT,
    source  VARCHAR(255)
);
CREATE INDEX IF NOT EXISTS idx_log_time ON gb_log (time);
CREATE INDEX IF NOT EXISTS idx_log_level ON gb_log (level);

-- ============================================
-- 10. gb_cloud_record — 云端录像记录
-- ============================================
CREATE TABLE IF NOT EXISTS gb_cloud_record
(
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    app             VARCHAR(255),
    stream          VARCHAR(255),
    call_id         VARCHAR(255),
    start_time      INTEGER,
    end_time        INTEGER,
    media_server_id VARCHAR(50),
    server_id       VARCHAR(50),
    file_name       VARCHAR(255),
    folder          VARCHAR(500),
    file_path       VARCHAR(500),
    collect         INTEGER     DEFAULT 0,
    file_size       INTEGER,
    time_len        REAL
);

-- ============================================
-- 10b. gb_common_region — 通用行政区域表（Phase 7.6 补齐，与 PG/MySQL 对齐）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_common_region
(
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id        VARCHAR(50)  NOT NULL,
    name             VARCHAR(255) NOT NULL,
    parent_id        INTEGER,
    parent_device_id VARCHAR(50)  DEFAULT NULL,
    create_time      VARCHAR(50)  NOT NULL,
    update_time      VARCHAR(50)  NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_common_region_device_id ON gb_common_region(device_id);

-- ============================================
-- 10c. gb_online_user — 在线用户（Phase 7.6 补齐）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_online_user
(
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    username      VARCHAR(100) NOT NULL,
    ip            VARCHAR(50),
    user_agent    VARCHAR(255),
    login_time    VARCHAR(50)  NOT NULL,
    last_active   VARCHAR(50)  NOT NULL,
    jwt_jti       VARCHAR(100),
    source        VARCHAR(20)  DEFAULT 'http'
);
CREATE INDEX IF NOT EXISTS idx_online_user_username ON gb_online_user(username);
CREATE INDEX IF NOT EXISTS idx_online_user_last_active ON gb_online_user(last_active);

-- ============================================
-- 10d. gb_cluster_node — 集群节点（Phase 7.6 补齐）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_cluster_node
(
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id      VARCHAR(100) NOT NULL,
    addr         VARCHAR(255) NOT NULL,
    role         VARCHAR(20)  DEFAULT 'primary',
    last_heartbeat_secs BIGINT NOT NULL,
    registered_at VARCHAR(50) NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_cluster_node_id ON gb_cluster_node(node_id);
CREATE INDEX IF NOT EXISTS idx_cluster_node_heartbeat ON gb_cluster_node(last_heartbeat_secs);

-- ============================================
-- 11. gb_device_alarm — 设备报警
-- ============================================
CREATE TABLE IF NOT EXISTS gb_device_alarm
(
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id         VARCHAR(50)  NOT NULL,
    channel_id        VARCHAR(50)  NOT NULL,
    alarm_priority    VARCHAR(50),
    alarm_method      VARCHAR(50),
    alarm_time        VARCHAR(50),
    alarm_description VARCHAR(255),
    longitude         REAL,
    latitude          REAL,
    alarm_type        VARCHAR(50),
    create_time       VARCHAR(50)  NOT NULL,
    handled           INTEGER      NOT NULL DEFAULT 0,
    handle_user       VARCHAR(50),
    handle_time       VARCHAR(50),
    handle_result     VARCHAR(255)
);

-- ============================================
-- 12. gb_device_mobile_position — 移动位置
-- ============================================
CREATE TABLE IF NOT EXISTS gb_device_mobile_position
(
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id     VARCHAR(50)  NOT NULL,
    channel_id    VARCHAR(50)  NOT NULL,
    device_name   VARCHAR(255),
    time          VARCHAR(50),
    longitude     REAL,
    latitude      REAL,
    altitude      REAL,
    speed         REAL,
    direction     REAL,
    report_source VARCHAR(50),
    create_time   VARCHAR(50)
);

-- ============================================
-- 13. gb_common_group — 通用分组
-- ============================================
CREATE TABLE IF NOT EXISTS gb_common_group
(
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id        VARCHAR(50)  NOT NULL,
    name             VARCHAR(255) NOT NULL,
    parent_id        INTEGER,
    parent_device_id VARCHAR(50) DEFAULT NULL,
    business_group   VARCHAR(50)  NOT NULL,
    create_time      VARCHAR(50)  NOT NULL,
    update_time      VARCHAR(50)  NOT NULL,
    civil_code       VARCHAR(50) DEFAULT NULL,
    alias            VARCHAR(255) DEFAULT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_common_group_device_platform ON gb_common_group(device_id);

-- ============================================
-- 14. gb_record_plan + gb_record_plan_item
-- ============================================
CREATE TABLE IF NOT EXISTS gb_record_plan
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    snap        INTEGER     DEFAULT 0,
    name        VARCHAR(255) NOT NULL,
    create_time VARCHAR(50),
    update_time VARCHAR(50)
);

CREATE TABLE IF NOT EXISTS gb_record_plan_item
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    "start"     INTEGER,
    stop        INTEGER,
    week_day    INTEGER,
    plan_id     INTEGER,
    create_time VARCHAR(50),
    update_time VARCHAR(50)
);

-- ============================================
-- 初始数据 — 默认管理员账户（与 PG/MySQL 一致）
-- admin / admin  (MD5: 21232f297a57a5a743894a0e4a801fc3)
-- ============================================
INSERT INTO gb_user_role (id, name, authority, create_time, update_time)
VALUES (1, 'admin', '0', '2021-04-13 14:14:57', '2021-04-13 14:14:57');

INSERT INTO gb_user (id, username, password, role_id, create_time, update_time, push_key)
VALUES (1, 'admin', '21232f297a57a5a743894a0e4a801fc3', 1,
        '2021-04-13 14:14:57', '2021-04-13 14:14:57',
        '3e80d1762a324d5b0ff636e0bd16f1e3');

-- ============================================
-- Phase 4.5: 流状态统一字段（stream_status 列）
-- ============================================
-- 注意：SQLite 不支持 `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`（旧版本）。
-- 应用层 lib.rs::init_db_tables 已检测 sqlite_master + pragma_table_info，
-- 故此处仅作纯迁移注释参考。运行时通过 `db::stream_push::ensure_stream_status_column`
-- 与 `db::stream_proxy::ensure_stream_status_column` 执行（依赖三态 cfg）。

-- 旧版本 SQLite 的可执行迁移（手动执行）：
-- ALTER TABLE gb_stream_proxy ADD COLUMN stream_status TEXT NOT NULL DEFAULT 'ready';
-- ALTER TABLE gb_stream_push  ADD COLUMN stream_status TEXT NOT NULL DEFAULT 'ready';
-- ============================================
-- Phase 6.1: JT/T 1078 终端表 (SQLite 之前未建，补建)
-- ============================================
CREATE TABLE IF NOT EXISTS gb_jt_terminal
(
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    phone_number    TEXT,
    terminal_id     TEXT,
    province_id     TEXT,
    province_text   TEXT,
    city_id         TEXT,
    city_text       TEXT,
    maker_id        TEXT,
    model           TEXT,
    plate_color     INTEGER,
    plate_no        TEXT,
    longitude       REAL,
    latitude        REAL,
    status          INTEGER DEFAULT 0,
    register_time   TEXT,
    update_time     TEXT NOT NULL,
    create_time     TEXT NOT NULL,
    geo_coord_sys   TEXT,
    media_server_id TEXT  DEFAULT 'auto',
    sdp_ip          TEXT,
    auth_code       TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_jt_device_id_device_id
    ON gb_jt_terminal (id, phone_number);

-- ============================================
-- Phase 6.1: JT/T 1078 终端通道（此前 SQLite 脚本缺失，补建；
--   已有旧库由 lib.rs 的 ensure_sqlite_upgrade_tables 启动时幂等补建）
-- ============================================
CREATE TABLE IF NOT EXISTS gb_jt_channel
(
    id             INTEGER PRIMARY KEY AUTOINCREMENT, -- 主键ID
    terminal_db_id INTEGER,                           -- 所属终端记录ID
    channel_id     INTEGER,                           -- 通道号
    has_audio      INTEGER DEFAULT 0,                 -- 是否有音频
    name           VARCHAR(255),                      -- 通道名称
    update_time    VARCHAR(50) NOT NULL,
    create_time    VARCHAR(50) NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS uk_jt_channel_terminal_channel
    ON gb_jt_channel (terminal_db_id, channel_id);

-- ============================================
-- Phase 6.4: JT/T 1078 媒体项 (录像检索结果)
-- ============================================
CREATE TABLE IF NOT EXISTS gb_jt_media_item
(
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    phone_number TEXT NOT NULL,
    channel_id   INTEGER NOT NULL,
    media_id     INTEGER NOT NULL,
    media_type   INTEGER,
    media_format INTEGER,
    event_code   INTEGER,
    start_time   TEXT,
    end_time     TEXT,
    file_path    TEXT,
    create_time  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_jt_media_item_phone ON gb_jt_media_item (phone_number);
CREATE INDEX IF NOT EXISTS idx_jt_media_item_time ON gb_jt_media_item (start_time, end_time);

-- ============================================
-- Phase 6.5: JT/T 1078 圆形区域 (围栏)
-- ============================================
CREATE TABLE IF NOT EXISTS gb_jt_area_circle
(
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    phone_number TEXT    NOT NULL,
    label        TEXT,
    center_lat   REAL    NOT NULL,
    center_lon   REAL    NOT NULL,
    radius_m     INTEGER NOT NULL,
    create_time  TEXT    NOT NULL,
    update_time  TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_jt_area_circle_phone ON gb_jt_area_circle (phone_number);

-- ============================================
-- Phase 6.5: JT/T 1078 多边形区域 (围栏)
-- ============================================
CREATE TABLE IF NOT EXISTS gb_jt_area_polygon
(
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    phone_number TEXT NOT NULL,
    label        TEXT,
    points_json  TEXT NOT NULL,
    create_time  TEXT NOT NULL,
    update_time  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_jt_area_polygon_phone ON gb_jt_area_polygon (phone_number);

-- ============================================
-- Phase 6.5: JT/T 1078 矩形区域 (围栏)
-- ============================================
CREATE TABLE IF NOT EXISTS gb_jt_area_rectangle
(
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    phone_number      TEXT NOT NULL,
    label             TEXT,
    left_top_lat      REAL NOT NULL,
    left_top_lon      REAL NOT NULL,
    right_bottom_lat  REAL NOT NULL,
    right_bottom_lon  REAL NOT NULL,
    create_time       TEXT NOT NULL,
    update_time       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_jt_area_rectangle_phone ON gb_jt_area_rectangle (phone_number);

-- ============================================
-- Phase 6.5: JT/T 1078 路线 (线路)
-- ============================================
CREATE TABLE IF NOT EXISTS gb_jt_route
(
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    phone_number    TEXT NOT NULL,
    label           TEXT,
    waypoints_json  TEXT NOT NULL,
    create_time     TEXT NOT NULL,
    update_time     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_jt_route_phone ON gb_jt_route (phone_number);

CREATE TABLE IF NOT EXISTS gb_catalog_region (device_id VARCHAR(50) NOT NULL, region_id VARCHAR(8) NOT NULL, name VARCHAR(255) NOT NULL, update_time VARCHAR(50) NOT NULL, PRIMARY KEY (device_id, region_id));
