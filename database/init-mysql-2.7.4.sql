/* GBServer 2.7.4 schema + initial data, converted to MySQL syntax */
SET NAMES utf8mb4;

/*建表*/
-- 存储国标设备的基础信息及在线状态
drop table IF EXISTS gb_device;
create table IF NOT EXISTS gb_device
(
    id                                  bigint auto_increment primary key COMMENT '主键ID',
    device_id                           varchar(50) not null COMMENT '国标设备编号',
    name                                varchar(255) COMMENT '设备名称',
    manufacturer                        varchar(255) COMMENT '设备厂商',
    model                               varchar(255) COMMENT '设备型号',
    firmware                            varchar(255) COMMENT '固件版本号',
    transport                           varchar(50) COMMENT '信令传输协议（TCP/UDP）',
    stream_mode                         varchar(50) COMMENT '拉流方式（主动/被动）',
    on_line                             bool    default false COMMENT '在线状态',
    register_time                       varchar(50) COMMENT '注册时间',
    keepalive_time                      varchar(50) COMMENT '最近心跳时间',
    ip                                  varchar(50) COMMENT '设备IP地址',
    create_time                         varchar(50) COMMENT '创建时间',
    update_time                         varchar(50) COMMENT '更新时间',
    port                                integer COMMENT '信令端口',
    expires                             integer COMMENT '注册有效期',
    subscribe_cycle_for_catalog         integer DEFAULT 0 COMMENT '目录订阅周期',
    subscribe_cycle_for_mobile_position integer DEFAULT 0 COMMENT '移动位置订阅周期',
    mobile_position_submission_interval integer DEFAULT 5 COMMENT '移动位置上报间隔',
    subscribe_cycle_for_alarm           integer DEFAULT 0 COMMENT '报警订阅周期',
    host_address                        varchar(50) COMMENT '设备域名/主机地址',
    charset                             varchar(50) COMMENT '信令字符集',
    ssrc_check                          bool    default false COMMENT '是否校验SSRC',
    geo_coord_sys                       varchar(50) COMMENT '坐标系类型',
    media_server_id                     varchar(50) default 'auto' COMMENT '绑定的流媒体服务ID',
    custom_name                         varchar(255) COMMENT '自定义显示名称',
    sdp_ip                              varchar(50) COMMENT 'SDP中携带的IP',
    local_ip                            varchar(50) COMMENT '本地局域网IP',
    password                            varchar(255) COMMENT '设备鉴权密码',
    as_message_channel                  bool    default false COMMENT '是否作为消息通道',
    heart_beat_interval                 integer COMMENT '心跳间隔',
    heart_beat_count                    integer COMMENT '心跳失败次数',
    position_capability                 integer COMMENT '定位能力标识',
    broadcast_push_after_ack            bool    default false COMMENT 'ACK后是否自动推流',
    server_id                           varchar(50) COMMENT '所属信令服务器ID',
    constraint uk_device_device unique (device_id)
);

-- 记录各设备上报的报警信息
drop table IF EXISTS gb_device_alarm;
create table IF NOT EXISTS gb_device_alarm
(
    id                bigint auto_increment primary key COMMENT '主键ID',
    device_id         varchar(50) not null COMMENT '国标设备ID',
    channel_id        varchar(50) not null COMMENT '报警关联的通道ID',
    alarm_priority    varchar(50) COMMENT '报警级别',
    alarm_method      varchar(50) COMMENT '报警方式（视频/语音等）',
    alarm_time        varchar(50) COMMENT '报警发生时间',
    alarm_description varchar(255) COMMENT '报警描述',
    longitude         double COMMENT '报警经度',
    latitude          double COMMENT '报警纬度',
    alarm_type        varchar(50) COMMENT '报警类型',
    create_time       varchar(50) not null COMMENT '数据入库时间',
    handled           tinyint(1) not null default 0 COMMENT '是否已处理',
    handle_user       varchar(50) COMMENT '处理人',
    handle_time       varchar(50) COMMENT '处理时间',
    handle_result     varchar(255) COMMENT '处理结论'
);

-- 存储移动位置订阅上报的数据
drop table IF EXISTS gb_device_mobile_position;
create table IF NOT EXISTS gb_device_mobile_position
(
    id              bigint auto_increment primary key COMMENT '主键ID',
    device_id       varchar(50) not null COMMENT '设备ID',
    channel_id      varchar(50) not null COMMENT '通道ID',
    device_name     varchar(255) COMMENT '设备名称',
    time            varchar(50) COMMENT '上报时间',
    longitude       double COMMENT '经度',
    latitude        double COMMENT '纬度',
    altitude        double COMMENT '海拔',
    speed           double COMMENT '速度',
    direction       double COMMENT '方向角',
    report_source   varchar(50) COMMENT '上报来源',
    create_time     varchar(50) COMMENT '入库时间'
);

-- 保存设备下的通道信息以及扩展属性
drop table IF EXISTS gb_device_channel;
create table IF NOT EXISTS gb_device_channel
(
    id                           bigint auto_increment primary key COMMENT '主键ID',
    device_id                    varchar(50) COMMENT '所属设备ID',
    name                         varchar(255) COMMENT '通道名称',
    manufacturer                 varchar(50) COMMENT '厂商',
    model                        varchar(50) COMMENT '型号',
    owner                        varchar(50) COMMENT '归属单位',
    civil_code                   varchar(50) COMMENT '行政区划代码',
    block                        varchar(50) COMMENT '区域/小区编号',
    address                      varchar(50) COMMENT '安装地址',
    parental                     integer COMMENT '是否有子节点',
    parent_id                    varchar(50) COMMENT '父级通道ID',
    safety_way                   integer COMMENT '安全防范等级',
    register_way                 integer COMMENT '注册方式',
    cert_num                     varchar(50) COMMENT '证书编号',
    certifiable                  integer COMMENT '是否可认证',
    err_code                     integer COMMENT '故障状态码',
    end_time                     varchar(50) COMMENT '服务截止时间',
    secrecy                      integer COMMENT '保密级别',
    ip_address                   varchar(50) COMMENT '设备IP地址',
    port                         integer COMMENT '设备端口',
    password                     varchar(255) COMMENT '访问密码',
    status                       varchar(50) COMMENT '在线状态',
    longitude                    double COMMENT '经度',
    latitude                     double COMMENT '纬度',
    ptz_type                     integer COMMENT '云台类型',
    position_type                integer COMMENT '点位类型',
    room_type                    integer COMMENT '房间类型',
    use_type                     integer COMMENT '使用性质',
    supply_light_type            integer COMMENT '补光方式',
    direction_type               integer COMMENT '朝向',
    resolution                   varchar(255) COMMENT '分辨率',
    business_group_id            varchar(255) COMMENT '业务分组ID',
    download_speed               varchar(255) COMMENT '下载/码流速率',
    svc_space_support_mod        integer COMMENT '空域SVC能力',
    svc_time_support_mode        integer COMMENT '时域SVC能力',
    create_time                  varchar(50) not null COMMENT '创建时间',
    update_time                  varchar(50) not null COMMENT '更新时间',
    sub_count                    integer COMMENT '子节点数量',
    stream_id                    varchar(255) COMMENT '绑定的流ID',
    has_audio                    bool default false COMMENT '是否有音频',
    gps_time                     varchar(50) COMMENT 'GPS定位时间',
    stream_identification        varchar(50) COMMENT '流标识',
    custom_name                  varchar(255) COMMENT '自定义名称',
    channel_type                 int  default 0 not null COMMENT '通道类型',
    map_level                    int  default 0 COMMENT '地图层级',
    gb_device_id                 varchar(50) COMMENT 'GB内的设备ID',
    gb_name                      varchar(255) COMMENT 'GB上报的名称',
    gb_manufacturer              varchar(255) COMMENT 'GB厂商',
    gb_model                     varchar(255) COMMENT 'GB型号',
    gb_owner                     varchar(255) COMMENT 'GB归属',
    gb_civil_code                varchar(255) COMMENT 'GB行政区划',
    gb_block                     varchar(255) COMMENT 'GB区域',
    gb_address                   varchar(255) COMMENT 'GB地址',
    gb_parental                  integer COMMENT 'GB子节点标识',
    point_type                   integer COMMENT '监控点类型',
    install_time                 TEXT,
    contact_info                 TEXT,
    record_save_days             INTEGER,
    gb_parent_id                 varchar(255) COMMENT 'GB父通道',
    gb_safety_way                integer COMMENT 'GB安全防范',
    gb_register_way              integer COMMENT 'GB注册方式',
    gb_cert_num                  varchar(50) COMMENT 'GB证书编号',
    gb_certifiable               integer COMMENT 'GB认证标志',
    gb_err_code                  integer COMMENT 'GB错误码',
    gb_end_time                  varchar(50) COMMENT 'GB截止时间',
    gb_secrecy                   integer COMMENT 'GB保密级别',
    gb_ip_address                varchar(50) COMMENT 'GB IP',
    gb_port                      integer COMMENT 'GB端口',
    gb_password                  varchar(50) COMMENT 'GB接入密码',
    gb_status                    varchar(50) COMMENT 'GB状态',
    gb_longitude                 double COMMENT 'GB经度',
    gb_latitude                  double COMMENT 'GB纬度',
    gb_business_group_id         varchar(50) COMMENT 'GB业务分组',
    gb_ptz_type                  integer COMMENT 'GB云台类型',
    gb_position_type             integer COMMENT 'GB点位类型',
    gb_room_type                 integer COMMENT 'GB房间类型',
    gb_use_type                  integer COMMENT 'GB用途',
    gb_supply_light_type         integer COMMENT 'GB补光',
    gb_direction_type            integer COMMENT 'GB朝向',
    gb_resolution                varchar(255) COMMENT 'GB分辨率',
    gb_download_speed            varchar(255) COMMENT 'GB码流速率',
    gb_svc_space_support_mod     integer COMMENT 'GB空域SVC',
    gb_svc_time_support_mode     integer COMMENT 'GB时域SVC',
    record_plan_id               integer COMMENT '绑定的录像计划ID',
    data_type                    integer not null COMMENT '数据类型标识',
    data_device_id               integer not null COMMENT '数据来源设备主键',
    gps_speed                    double COMMENT 'GPS速度',
    gps_altitude                 double COMMENT 'GPS海拔',
    gps_direction                double COMMENT 'GPS方向',
    enable_broadcast             integer default 0 COMMENT '是否支持广播',
    index (data_type),
    index (data_device_id),
    constraint uk_gb_unique_channel unique (gb_device_id)
);

-- 媒体服务器（如 ZLM）节点信息
drop table IF EXISTS gb_media_server;
create table IF NOT EXISTS gb_media_server
(
    id                  varchar(255) primary key COMMENT '媒体服务器ID',
    ip                  varchar(50) COMMENT '服务器IP',
    hook_ip             varchar(50) COMMENT 'hook回调IP',
    sdp_ip              varchar(50) COMMENT 'SDP中使用的IP',
    stream_ip           varchar(50) COMMENT '推流使用的IP',
    http_port           integer COMMENT 'HTTP端口',
    http_ssl_port       integer COMMENT 'HTTPS端口',
    rtmp_port           integer COMMENT 'RTMP端口',
    rtmp_ssl_port       integer COMMENT 'RTMPS端口',
    rtp_proxy_port      integer COMMENT 'RTP代理端口',
    rtsp_port           integer COMMENT 'RTSP端口',
    rtsp_ssl_port       integer COMMENT 'RTSPS端口',
    flv_port            integer COMMENT 'FLV端口',
    flv_ssl_port        integer COMMENT 'FLV HTTPS端口',
    mp4_port            integer COMMENT 'MP4点播端口',
    mp4_ssl_port        integer COMMENT 'MP4 HTTPS端口',
    ws_flv_port         integer COMMENT 'WS-FLV端口',
    ws_flv_ssl_port     integer COMMENT 'WS-FLV HTTPS端口',
    jtt_proxy_port      integer COMMENT 'JT/T代理端口',
    auto_config         bool                  default false COMMENT '是否自动配置',
    secret              varchar(50) COMMENT 'ZLM校验密钥',
    type                varchar(50) default 'zlm' COMMENT '节点类型',
    rtp_enable          bool                  default false COMMENT '是否开启RTP',
    rtp_port_range      varchar(50) COMMENT 'RTP端口范围',
    send_rtp_port_range varchar(50) COMMENT '发送RTP端口范围',
    rtc_extern_ip varchar(100) COMMENT 'WebRTC对外通告IP(rtc.externIP)',
    record_assist_port  integer COMMENT '录像辅助端口',
    default_server      bool                  default false COMMENT '是否默认节点',
    enabled             bool                  default true COMMENT '是否参与选路（0=暂时下线）',
    create_time         varchar(50) COMMENT '创建时间',
    update_time         varchar(50) COMMENT '更新时间',
    hook_alive_interval integer COMMENT 'hook心跳间隔',
    record_path         varchar(255) COMMENT '录像目录',
    record_day          integer               default 7 COMMENT '录像保留天数',
    transcode_suffix    varchar(255) COMMENT '转码指令后缀',
    server_id           varchar(50) COMMENT '对应信令服务器ID',
    -- Phase 4.4: 节点健康状态（true=online, false=offline）
    status              bool                  default true COMMENT '在线状态',
    -- Phase 4.4: 最后 keepalive 时间（RFC3339）
    last_keepalive_time varchar(50) COMMENT '最后keepalive时间',
    -- Phase 4 follow-up: keepalive_grace_count 连续丢失计数
    consecutive_misses  integer               default 0 COMMENT '连续丢失计数',
    -- Phase 4 follow-up: 累计流量字节
    total_bytes         bigint                default 0 COMMENT '累计流量字节',
    -- Phase 4 follow-up: 当前活动流数
    active_stream_count integer               default 0 COMMENT '当前活动流数',
    constraint uk_media_server_unique_ip_http_port unique (ip, http_port, server_id)
);

-- 上级国标平台注册信息
drop table IF EXISTS gb_platform;
create table IF NOT EXISTS gb_platform
(
    id                    bigint auto_increment primary key COMMENT '主键ID',
    enable                bool default false COMMENT '是否启用该平台注册',
    name                  varchar(255) COMMENT '平台名称',
    server_gb_id          varchar(50) COMMENT '上级平台国标编码',
    server_gb_domain      varchar(50) COMMENT '上级平台域编码',
    server_ip             varchar(50) COMMENT '上级平台IP',
    server_port           integer COMMENT '上级平台注册端口',
    device_gb_id          varchar(50) COMMENT '本平台向上注册的国标编码',
    device_ip             varchar(50) COMMENT '本平台信令IP',
    device_port           varchar(50) COMMENT '本平台信令端口',
    username              varchar(255) COMMENT '注册用户名',
    password              varchar(50) COMMENT '注册密码',
    expires               varchar(50) COMMENT '注册有效期',
    keep_timeout          varchar(50) COMMENT '心跳超时时间',
    transport             varchar(50) COMMENT '传输协议（UDP/TCP）',
    civil_code            varchar(50) COMMENT '行政区划代码',
    manufacturer          varchar(255) COMMENT '厂商',
    model                 varchar(255) COMMENT '型号',
    address               varchar(255) COMMENT '地址',
    character_set         varchar(50) COMMENT '字符集',
    ptz                   bool default false COMMENT '是否支持PTZ',
    rtcp                  bool default false COMMENT '是否开启RTCP',
    status                bool default false COMMENT '注册状态',
    catalog_group         integer COMMENT '目录分组方式',
    register_way          integer COMMENT '注册方式',
    secrecy               integer COMMENT '保密级别',
    create_time           varchar(50) COMMENT '创建时间',
    update_time           varchar(50) COMMENT '更新时间',
    as_message_channel    bool default false COMMENT '是否作为消息通道',
    catalog_with_platform integer default 1 COMMENT '是否推送平台目录',
    catalog_with_group    integer default 1 COMMENT '是否推送分组目录',
    catalog_with_region   integer default 1 COMMENT '是否推送区域目录',
    auto_push_channel     bool default true COMMENT '是否自动推送通道',
    send_stream_ip        varchar(50) COMMENT '推流时使用的IP',
    server_id             varchar(50) COMMENT '对应信令服务器ID',
    constraint uk_platform_unique_server_gb_id unique (server_gb_id)
);

-- 国标平台下发的通道映射关系
drop table IF EXISTS gb_platform_channel;
create table IF NOT EXISTS gb_platform_channel
(
    id                           bigint auto_increment primary key COMMENT '主键ID',
    platform_id                  integer COMMENT '平台ID',
    device_channel_id            integer COMMENT '本地通道表主键',
    custom_device_id             varchar(50) COMMENT '自定义国标编码',
    custom_name                  varchar(255) COMMENT '自定义名称',
    custom_manufacturer          varchar(50) COMMENT '自定义厂商',
    custom_model                 varchar(50) COMMENT '自定义型号',
    custom_owner                 varchar(50) COMMENT '自定义归属',
    custom_civil_code            varchar(50) COMMENT '自定义行政区划',
    custom_block                 varchar(50) COMMENT '自定义区域',
    custom_address               varchar(50) COMMENT '自定义地址',
    custom_parental              integer COMMENT '自定义父/子标识',
    custom_parent_id             varchar(50) COMMENT '自定义父节点',
    custom_safety_way            integer COMMENT '自定义安全防范',
    custom_register_way          integer COMMENT '自定义注册方式',
    custom_cert_num              varchar(50) COMMENT '自定义证书编号',
    custom_certifiable           integer COMMENT '自定义可认证标志',
    custom_err_code              integer COMMENT '自定义错误码',
    custom_end_time              varchar(50) COMMENT '自定义截止时间',
    custom_secrecy               integer COMMENT '自定义保密级别',
    custom_ip_address            varchar(50) COMMENT '自定义IP',
    custom_port                  integer COMMENT '自定义端口',
    custom_password              varchar(255) COMMENT '自定义密码',
    custom_status                varchar(50) COMMENT '自定义状态',
    custom_longitude             double COMMENT '自定义经度',
    custom_latitude              double COMMENT '自定义纬度',
    custom_ptz_type              integer COMMENT '自定义云台类型',
    custom_position_type         integer COMMENT '自定义点位类型',
    custom_room_type             integer COMMENT '自定义房间类型',
    custom_use_type              integer COMMENT '自定义用途',
    custom_supply_light_type     integer COMMENT '自定义补光',
    custom_direction_type        integer COMMENT '自定义朝向',
    custom_resolution            varchar(255) COMMENT '自定义分辨率',
    custom_business_group_id     varchar(255) COMMENT '自定义业务分组',
    custom_download_speed        varchar(255) COMMENT '自定义码流速率',
    custom_svc_space_support_mod integer COMMENT '自定义空域SVC',
    custom_svc_time_support_mode integer COMMENT '自定义时域SVC',
    constraint uk_platform_gb_channel_platform_id_catalog_id_device_channel_id unique (platform_id, device_channel_id),
    constraint uk_platform_gb_channel_device_id unique (custom_device_id)
);

-- 平台与分组（行政区划/组织）关系
drop table IF EXISTS gb_platform_group;
create table IF NOT EXISTS gb_platform_group
(
    id          bigint auto_increment primary key COMMENT '主键ID',
    platform_id integer COMMENT '平台ID',
    group_id    integer COMMENT '分组ID',
    constraint uk_gb_platform_group_platform_id_group_id unique (platform_id, group_id)
);

-- 平台与区域关系
drop table IF EXISTS gb_platform_region;
create table IF NOT EXISTS gb_platform_region
(
    id          bigint auto_increment primary key COMMENT '主键ID',
    platform_id integer COMMENT '平台ID',
    region_id   integer COMMENT '区域ID',
    constraint uk_gb_platform_region_platform_id_group_id unique (platform_id, region_id)
);

-- 媒体服务器 IP 白名单（Phase 4.2）
drop table IF EXISTS gb_media_server_white_list;
create table IF NOT EXISTS gb_media_server_white_list
(
    id              bigint auto_increment primary key COMMENT '主键ID',
    media_server_id varchar(255) NOT NULL COMMENT '媒体服务器ID',
    cidr            varchar(50)  NOT NULL COMMENT 'CIDR 网段',
    create_time     varchar(50) COMMENT '创建时间',
    INDEX idx_media_server_white_list_server_id (media_server_id)
) COMMENT '媒体服务器 IP 白名单（hook 鉴权）';

-- 拉流代理/转推配置
drop table IF EXISTS gb_stream_proxy;
create table IF NOT EXISTS gb_stream_proxy
(
    id                         bigint auto_increment primary key COMMENT '主键ID',
    type                       varchar(50) COMMENT '代理类型（拉流/推流）',
    app                        varchar(255) COMMENT '应用名',
    stream                     varchar(255) COMMENT '流ID',
    src_url                    varchar(255) COMMENT '源地址',
    timeout                    integer COMMENT '拉流超时时间',
    ffmpeg_cmd_key             varchar(255) COMMENT 'FFmpeg命令模板键',
    rtsp_type                  varchar(50) COMMENT 'RTSP拉流方式',
    media_server_id            varchar(50) COMMENT '指定媒体服务器ID',
    enable_audio               bool default false COMMENT '是否启用音频',
    enable_mp4                 bool default false COMMENT '是否录制MP4',
    pulling                    bool default false COMMENT '当前是否在拉流',
    enable                     bool default false COMMENT '是否启用该代理',
    create_time                varchar(50) COMMENT '创建时间',
    name                       varchar(255) COMMENT '代理名称',
    update_time                varchar(50) COMMENT '更新时间',
    stream_key                 varchar(255) COMMENT '唯一流标识',
    server_id                  varchar(50) COMMENT '信令服务器ID',
    enable_disable_none_reader bool default false COMMENT '是否无人观看时自动停流',
    relates_media_server_id    varchar(50) COMMENT '关联的媒体服务器ID',
    stream_status              varchar(32) default 'ready' COMMENT 'Phase 4.5 统一流状态: ready|pushing|active|stopped|failed',
    constraint uk_stream_proxy_app_stream unique (app, stream)
);

-- 推流会话记录
drop table IF EXISTS gb_stream_push;
create table IF NOT EXISTS gb_stream_push
(
    id                 bigint auto_increment primary key COMMENT '主键ID',
    app                varchar(255) COMMENT '应用名',
    stream             varchar(255) COMMENT '流ID',
    create_time        varchar(50) COMMENT '创建时间',
    media_server_id    varchar(50) COMMENT '推流所在媒体服务器',
    server_id          varchar(50) COMMENT '信令服务器ID',
    push_time          varchar(50) COMMENT '推流开始时间',
    status             bool default false COMMENT '推流状态',
    update_time        varchar(50) COMMENT '更新时间',
    pushing            bool default false COMMENT '是否正在推流',
    self               bool default false COMMENT '是否本地发起',
    start_offline_push bool default true COMMENT '是否离线后自动重推',
    stream_status      varchar(32) default 'ready' COMMENT 'Phase 4.5 统一流状态: ready|pushing|active|stopped|failed',
    gb_device_id       varchar(50) COMMENT '绑定的国标设备ID',
    gb_channel_id      varchar(50) COMMENT '绑定的国标通道ID',
    constraint uk_stream_push_app_stream unique (app, stream)
);

-- 云端录像记录
drop table IF EXISTS gb_cloud_record;
create table IF NOT EXISTS gb_cloud_record
(
    id              bigint auto_increment primary key COMMENT '主键ID',
    app             varchar(255) COMMENT '应用名',
    stream          varchar(255) COMMENT '流ID',
    call_id         varchar(255) COMMENT '会话ID',
    start_time      bigint COMMENT '录像开始时间',
    end_time        bigint COMMENT '录像结束时间',
    media_server_id varchar(50) COMMENT '媒体服务器ID',
    server_id       varchar(50) COMMENT '信令服务器ID',
    file_name       varchar(255) COMMENT '文件名',
    folder          varchar(500) COMMENT '目录',
    file_path       varchar(500) COMMENT '完整路径',
    collect         bool default false COMMENT '是否收藏',
    file_size       bigint COMMENT '文件大小',
    time_len        double COMMENT '时长'
);

-- 平台用户信息
drop table IF EXISTS gb_user;
create table IF NOT EXISTS gb_user
(
    id          bigint auto_increment primary key COMMENT '主键ID',
    username    varchar(255) COMMENT '用户名',
    password    varchar(255) COMMENT '密码（MD5）',
    role_id     integer COMMENT '角色ID',
    create_time varchar(50) COMMENT '创建时间',
    update_time varchar(50) COMMENT '更新时间',
    push_key    varchar(50) COMMENT '推送密钥',
    constraint uk_user_username unique (username)
);

-- 用户角色信息
drop table IF EXISTS gb_user_role;
create table IF NOT EXISTS gb_user_role
(
    id          bigint auto_increment primary key COMMENT '主键ID',
    name        varchar(50) COMMENT '角色名称',
    authority   varchar(50) COMMENT '权限标识',
    create_time varchar(50) COMMENT '创建时间',
    update_time varchar(50) COMMENT '更新时间'
);


drop table IF EXISTS gb_user_api_key;
create table IF NOT EXISTS gb_user_api_key
(
    id          bigint auto_increment primary key COMMENT '主键ID',
    user_id     bigint COMMENT '关联用户ID',
    app         varchar(255) COMMENT '应用标识',
    api_key     text COMMENT 'API Key',
    expired_at  bigint COMMENT '过期时间戳',
    remark      varchar(255) COMMENT '备注',
    enable      bool default true COMMENT '是否启用',
    create_time varchar(50) COMMENT '创建时间',
    update_time varchar(50) COMMENT '更新时间'
);


/*初始数据*/
-- 初始化管理员账号，账号admin 密码admin（MD5加密后）
INSERT INTO gb_user
VALUES (1, 'admin', '21232f297a57a5a743894a0e4a801fc3', 1, '2021-04-13 14:14:57', '2021-04-13 14:14:57',
        '3e80d1762a324d5b0ff636e0bd16f1e3');
-- 初始化管理员角色
INSERT INTO gb_user_role
VALUES (1, 'admin', '0', '2021-04-13 14:14:57', '2021-04-13 14:14:57');

-- 通用分组表，存储行业或组织结构
drop table IF EXISTS gb_common_group;
create table IF NOT EXISTS gb_common_group
(
    id               bigint auto_increment primary key COMMENT '主键ID',
    device_id        varchar(50)  NOT NULL COMMENT '分组对应的平台或设备ID',
    name             varchar(255) NOT NULL COMMENT '分组名称',
    parent_id        int COMMENT '父级分组ID',
    parent_device_id varchar(50) DEFAULT NULL COMMENT '父级分组对应的设备ID',
    business_group   varchar(50)  NOT NULL COMMENT '业务分组编码',
    create_time      varchar(50)  NOT NULL COMMENT '创建时间',
    update_time      varchar(50)  NOT NULL COMMENT '更新时间',
    civil_code       varchar(50) default null COMMENT '行政区划代码',
    alias            varchar(255) default null COMMENT '别名',
    constraint uk_common_group_device_platform unique (device_id)
);

-- 通用行政区域表
drop table IF EXISTS gb_common_region;
create table IF NOT EXISTS gb_common_region
(
    id               bigint auto_increment primary key COMMENT '主键ID',
    device_id        varchar(50)  NOT NULL COMMENT '区域对应的平台或设备ID',
    name             varchar(255) NOT NULL COMMENT '区域名称',
    parent_id        int COMMENT '父级区域ID',
    parent_device_id varchar(50) DEFAULT NULL COMMENT '父级区域的设备ID',
    create_time      varchar(50)  NOT NULL COMMENT '创建时间',
    update_time      varchar(50)  NOT NULL COMMENT '更新时间',
    constraint uk_common_region_device_id unique (device_id)
);

-- 录像计划基础信息
drop table IF EXISTS gb_record_plan;
create table IF NOT EXISTS gb_record_plan
(
    id              bigint auto_increment primary key COMMENT '主键ID',
    snap            bool default false COMMENT '是否抓图计划',
    name            varchar(255) NOT NULL COMMENT '计划名称',
    create_time     varchar(50) COMMENT '创建时间',
    update_time     varchar(50) COMMENT '更新时间'
);

-- 录像计划条目表
drop table IF EXISTS gb_record_plan_item;
create table IF NOT EXISTS gb_record_plan_item
(
    id              bigint auto_increment primary key COMMENT '主键ID',
    start           int COMMENT '开始时间（分钟）',
    stop            int COMMENT '结束时间（分钟）',
    week_day        int COMMENT '星期（0-6）',
    plan_id         int COMMENT '所属录像计划ID',
    create_time     varchar(50) COMMENT '创建时间',
    update_time     varchar(50) COMMENT '更新时间'
);

-- 交通部 JT/T 1076 终端信息
drop table IF EXISTS gb_jt_terminal;
create table IF NOT EXISTS gb_jt_terminal (
                                 id bigint auto_increment primary key COMMENT '主键ID',
                                 phone_number varchar(50) COMMENT '终端SIM卡号',
                                 terminal_id varchar(50) COMMENT '终端设备ID',
                                 province_id varchar(50) COMMENT '所在省份ID',
                                 province_text varchar(100) COMMENT '所在省份名称',
                                 city_id varchar(50) COMMENT '所在城市ID',
                                 city_text varchar(100) COMMENT '所在城市名称',
                                 maker_id varchar(50) COMMENT '厂商ID',
                                 model varchar(50) COMMENT '终端型号',
                                 plate_color int COMMENT '车牌颜色',
                                 plate_no varchar(50) COMMENT '车牌号码',
                                 longitude double COMMENT '经度',
                                 latitude double COMMENT '纬度',
                                 status bool default false COMMENT '在线状态',
                                 register_time varchar(50) default null COMMENT '注册时间',
                                 update_time varchar(50) not null COMMENT '更新时间',
                                 create_time varchar(50) not null COMMENT '创建时间',
                                 geo_coord_sys varchar(50) COMMENT '坐标系',
                                 media_server_id varchar(50) default 'auto' COMMENT '媒体服务器ID',
                                 sdp_ip varchar(50) COMMENT 'SDP IP',
                                 auth_code varchar(64) COMMENT 'Phase 6.1: 终端注册鉴权码（0x8100 应答）',
                                 constraint uk_jt_device_id_device_id unique (id, phone_number)
);

-- 交通部 JT/T 1076 通道信息
drop table IF EXISTS gb_jt_channel;
create table IF NOT EXISTS gb_jt_channel (
                               id bigint auto_increment primary key COMMENT '主键ID',
                               terminal_db_id integer COMMENT '所属终端记录ID',
                               channel_id integer COMMENT '通道号',
                               has_audio bool default false COMMENT '是否有音频',
                               name varchar(255) COMMENT '通道名称',
                               update_time varchar(50) not null COMMENT '更新时间',
                               create_time varchar(50) not null COMMENT '创建时间',
                               constraint uk_jt_channel_id_device_id unique (terminal_db_id, channel_id)
);

-- ============================================
-- Phase 4.5: 流状态统一字段（stream_status 列幂等迁移）
-- ============================================
-- MySQL 8 不支持 `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`，借助
-- information_schema 检测列是否存在后条件执行（应用层
-- db::stream_push::ensure_stream_status_column / db::stream_proxy::ensure_stream_status_column
-- 已封装等价逻辑，可重入）。此处保留纯 SQL 注释参考：
--
--   SELECT COUNT(*) FROM information_schema.columns
--   WHERE table_schema = DATABASE() AND table_name = 'gb_stream_push'
--     AND column_name = 'stream_status';
--   -- 若为 0:
--   ALTER TABLE gb_stream_push ADD COLUMN stream_status varchar(32) DEFAULT 'ready';
--
--   SELECT COUNT(*) FROM information_schema.columns
--   WHERE table_schema = DATABASE() AND table_name = 'gb_stream_proxy'
--     AND column_name = 'stream_status';
--   -- 若为 0:
--   ALTER TABLE gb_stream_proxy ADD COLUMN stream_status varchar(32) DEFAULT 'ready';

-- ============================================
-- Phase 6.4: JT/T 1078 媒体项 (录像检索结果)
-- ============================================
drop table IF EXISTS gb_jt_media_item;
create table IF NOT EXISTS gb_jt_media_item (
    id           bigint auto_increment primary key COMMENT '主键ID',
    phone_number varchar(50) NOT NULL COMMENT '终端SIM卡号',
    channel_id   integer NOT NULL COMMENT '通道号',
    media_id     bigint NOT NULL COMMENT '媒体ID',
    media_type   integer COMMENT '媒体类型',
    media_format integer COMMENT '媒体格式',
    event_code   integer COMMENT '事件码',
    start_time   varchar(50) COMMENT '开始时间',
    end_time     varchar(50) COMMENT '结束时间',
    file_path    varchar(255) COMMENT '文件路径',
    create_time  varchar(50) NOT NULL COMMENT '创建时间'
);
CREATE INDEX idx_jt_media_item_phone ON gb_jt_media_item (phone_number);
CREATE INDEX idx_jt_media_item_time ON gb_jt_media_item (start_time, end_time);

-- ============================================
-- Phase 7.6 补齐：在线用户 + 集群节点
-- ============================================
CREATE TABLE IF NOT EXISTS gb_online_user
(
    id            BIGINT AUTO_INCREMENT PRIMARY KEY,
    username      VARCHAR(100) NOT NULL,
    ip            VARCHAR(50),
    user_agent    VARCHAR(255),
    login_time    VARCHAR(50)  NOT NULL,
    last_active   VARCHAR(50)  NOT NULL,
    jwt_jti       VARCHAR(100),
    source        VARCHAR(20)  DEFAULT 'http'
) COMMENT '在线用户表';
CREATE INDEX idx_online_user_username ON gb_online_user(username);
CREATE INDEX idx_online_user_last_active ON gb_online_user(last_active);

CREATE TABLE IF NOT EXISTS gb_cluster_node
(
    id           BIGINT AUTO_INCREMENT PRIMARY KEY,
    node_id      VARCHAR(100) NOT NULL,
    addr         VARCHAR(255) NOT NULL,
    role         VARCHAR(20)  DEFAULT 'primary',
    last_heartbeat_secs BIGINT NOT NULL,
    registered_at VARCHAR(50) NOT NULL
) COMMENT '集群节点表';
CREATE UNIQUE INDEX uk_cluster_node_id ON gb_cluster_node(node_id);
CREATE INDEX idx_cluster_node_heartbeat ON gb_cluster_node(last_heartbeat_secs);

-- JT1078 区域/路线（2026-09-12 补齐：此前仅 SQLite 有此 4 张表）
create table IF NOT EXISTS gb_jt_area_circle (
    id           bigint auto_increment primary key COMMENT '主键ID',
    phone_number varchar(50) NOT NULL COMMENT '终端SIM卡号',
    label        varchar(255) COMMENT '围栏名称',
    center_lat   double NOT NULL COMMENT '中心纬度',
    center_lon   double NOT NULL COMMENT '中心经度',
    radius_m     integer NOT NULL COMMENT '半径(米)',
    create_time  varchar(50) NOT NULL COMMENT '创建时间',
    update_time  varchar(50) NOT NULL COMMENT '更新时间'
);
CREATE INDEX idx_jt_area_circle_phone ON gb_jt_area_circle (phone_number);

create table IF NOT EXISTS gb_jt_area_polygon (
    id           bigint auto_increment primary key COMMENT '主键ID',
    phone_number varchar(50) NOT NULL COMMENT '终端SIM卡号',
    label        varchar(255) COMMENT '围栏名称',
    points_json  text NOT NULL COMMENT '顶点 JSON',
    create_time  varchar(50) NOT NULL COMMENT '创建时间',
    update_time  varchar(50) NOT NULL COMMENT '更新时间'
);
CREATE INDEX idx_jt_area_polygon_phone ON gb_jt_area_polygon (phone_number);

create table IF NOT EXISTS gb_jt_area_rectangle (
    id               bigint auto_increment primary key COMMENT '主键ID',
    phone_number     varchar(50) NOT NULL COMMENT '终端SIM卡号',
    label            varchar(255) COMMENT '围栏名称',
    left_top_lat     double NOT NULL COMMENT '左上纬度',
    left_top_lon     double NOT NULL COMMENT '左上经度',
    right_bottom_lat double NOT NULL COMMENT '右下纬度',
    right_bottom_lon double NOT NULL COMMENT '右下经度',
    create_time      varchar(50) NOT NULL COMMENT '创建时间',
    update_time      varchar(50) NOT NULL COMMENT '更新时间'
);
CREATE INDEX idx_jt_area_rectangle_phone ON gb_jt_area_rectangle (phone_number);

create table IF NOT EXISTS gb_jt_route (
    id             bigint auto_increment primary key COMMENT '主键ID',
    phone_number   varchar(50) NOT NULL COMMENT '终端SIM卡号',
    label          varchar(255) COMMENT '路线名称',
    waypoints_json text NOT NULL COMMENT '途经点 JSON',
    create_time    varchar(50) NOT NULL COMMENT '创建时间',
    update_time    varchar(50) NOT NULL COMMENT '更新时间'
);
CREATE INDEX idx_jt_route_phone ON gb_jt_route (phone_number);

-- 平台目录（2026-09-12 新增，原因同 PostgreSQL 注释）
create table IF NOT EXISTS gb_platform_catalog (
    id             bigint auto_increment primary key COMMENT '主键ID',
    gb_id          VARCHAR(20),
    name           varchar(255) COMMENT '目录名称',
    parent         varchar(255) COMMENT '父节点',
    civil_code     varchar(50) COMMENT '行政区划编码',
    business_group varchar(255) COMMENT '业务分组',
    platform_id    integer COMMENT '平台ID',
    create_time    varchar(50) COMMENT '创建时间',
    update_time    varchar(50) COMMENT '更新时间',
    CONSTRAINT uk_platform_catalog_gb_id UNIQUE (platform_id, gb_id)
);
CREATE INDEX idx_platform_catalog_platform ON gb_platform_catalog (platform_id);

-- 系统日志（2026-09-12 新增，原因见 SQLite 注释）
create table IF NOT EXISTS gb_log (
    id      bigint auto_increment primary key COMMENT '主键ID',
    time    varchar(50) NOT NULL COMMENT '时间',
    level   varchar(16) NOT NULL COMMENT '级别',
    logger  varchar(255) COMMENT 'logger 名称',
    thread  varchar(64) COMMENT '线程',
    message text COMMENT '消息',
    source  varchar(255) COMMENT '来源'
);
CREATE INDEX idx_log_time ON gb_log (time);
CREATE INDEX idx_log_level ON gb_log (level);

CREATE TABLE IF NOT EXISTS gb_catalog_region (device_id VARCHAR(50) NOT NULL, region_id VARCHAR(8) NOT NULL, name VARCHAR(255) NOT NULL, update_time VARCHAR(50) NOT NULL, PRIMARY KEY (device_id, region_id));
