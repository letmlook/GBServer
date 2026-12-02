# GBServer 2.0.0 迭代路线图

## 2026-12-02 后续待做清单（阶段七至十一）

阶段一至六已完成并推送（`v2.0` 至 `921633e`）。本节是**后续待做事项的唯一清单**：
每个阶段一张表，写明现状（代码位置以 `921633e` 为准）、要做什么、怎么算完成；
[`OPEN_ISSUES.md`](OPEN_ISSUES.md) 只维护条目的状态与证据。与下方各节冲突时以本节为准。

执行规则不变：每个阶段做完停下汇报、等确认再进下一个；对设备可见的改动只经模拟器
验证时如实写成「未真机验收」；标「需用户决定」的事项先问再做。

标记：**设备**＝对设备/终端可见的协议改动；**真机**＝只有真实设备能验收；
**决定**＝需用户决定；**契约**＝改变对外接口的行为。

### 阶段七：JT1078 按标准补齐

代码注释里 JT/T 808-2013 与 2019 的编号混用；下表的「标准」按 2019 版消息表
（`0x8103` 设置终端参数、`0x8104` 查询终端参数、`0x8105` 终端控制、`0x8106` 查询指定终端参数、
`0x8107` 查询终端属性；应答 `0x0104` 查询终端参数应答、`0x0107` 查询终端属性应答）。

| 编号 | 事项 | 现状（代码位置） | 要做什么 | 验收 | 标记 |
|---|---|---|---|---|---|
| 7.1 | 查询终端属性与应答解析 | 查询终端属性发的是 `0x8106`（标准里是 `0x8107`）：`src/jt1078/manager.rs:589`、`:1275`、`src/jt1078/command.rs:358`。应答 `0x0107` 被当「查询参数应答」解析，`0x0104` 落到 `Unknown`：`src/jt1078/session.rs:379`。`send_query_params_and_wait` 丢弃等待、恒返回空列表，且没有调用方：`src/jt1078/manager.rs:1245`。于是 `GET /api/jt1078/config/get`、`attribute`、`media/attribute` 不读终端应答，回库字段加写死的默认值：`src/handlers/jt1078.rs:1795`、`:1899`、`:2493`。 | 改发 `0x8107`；补 `0x0104` / `0x0107` 两个解析分支并接回等待方；三个接口返回终端真实数据，拿不到时明确回「未知」。设置终端参数 `0x8103`、查询终端参数 `0x8104`、终端控制 `0x8105` 的编号与标准一致，不用改。 | 报文单测；模拟器按标准应答后三个接口回终端数据；`cargo test --test jt1078_e2e_test` | 设备 真机 |
| 7.2 | `0x9101` / `0x9201` 不带服务器地址 | 实时视频请求正文只有通道号、指令、码流类型；回放请求没有服务器 IP 与端口：`src/jt1078/command.rs:136`、`:149`，`src/jt1078/manager.rs:1125`、`:1208`。标准正文含服务器 IP、TCP/UDP 端口、数据类型、码流类型。 | 从配置取媒体服务器地址与端口写进正文（多节点时用选中的 ZLM）。 | 报文单测逐字段断言；模拟器解析出地址 | 设备 真机 |
| 7.3 | 文本信息正文 | `0x8300` 正文在标志位后多写 5 个零字节，标志位只有「紧急」一位可设：`src/jt1078/command.rs:314`；请求体只有手机号与正文：`src/handlers/jt1078.rs:2183`。 | 按「标志 + 文本类型 + 文本」重排正文；标志位开放 TTS、显示等位的设置。 | 报文单测对照标准示例 | 设备 真机 |
| 7.4 | 驾驶员信息是拼出来的 | `GET /api/jt1078/driver-information` 丢弃终端应答，拿车牌号当姓名、终端号当从业资格证号，或写死「驾驶员」「123456789012345678」：`src/handlers/jt1078.rs:2266`；`0x0702` 没有实现。 | 解析并存储 `0x0702`，接口回真实数据。 | 模拟器上报后接口回上报值 | 设备 |
| 7.5 | 拍照/多媒体上传没有接收方 | `media_upload_one` 回一个不存在的地址 `/api/jt1078/media/upload/{id}`：`src/handlers/jt1078.rs:2904`；终端上传的 `0x0801` 只取首帧，`MediaItem` 被丢弃：`src/jt1078/session.rs:350`、`src/jt1078/manager.rs:798`。 | 文件落盘加下载路由；`0x0801` 分片合并、`0x0802` 应答。 | 模拟器上传一张图片后可下载 | 设备 真机 |
| 7.6 | 媒体端口不是 JT/T 1078 | `jt1078.tcp_port` / `udp_port`（默认 60000）上的监听用自定义分帧（"Mode A"），不是 1078 的 RTP 头；非 808 字节转给 `feed_bytes`，数据帧只打 debug 日志：`src/jt1078/frame.rs:3`、`src/jt1078/session.rs:120`、`src/jt1078/server.rs:376`。已知偏差列在 `src/jt1078/mod.rs:10`。 | 二选一：实现标准 1078 收流并转推 ZLM；或关掉这个监听、统一走 ZLM 自带的 JT1078 端口。 | 选定后由模拟终端推流、浏览器可播 | 决定 |
| 7.7 | 围栏与 PTZ 的下发路径 | 模块里围栏只有 `0x8600` 一个字面量，且它的构造函数没有调用方：`src/jt1078/command.rs:572`；PTZ 用 `0x9301`（标准消息表里没有找到这一条）：`src/jt1078/manager.rs:1120`。 | 核对区域与路线接口（`src/handlers/jt1078_extra.rs:109`–`620`）现在是否只落库；按标准补设置/删除区域与路线的下发；PTZ 编号对照标准原文与终端厂商定义。 | 报文单测；模拟器收到并回执 | 设备 决定 |
| 7.8 | 位置上报的附加信息 | `0x0200` 只解析 28 字节基本块，附加信息项（里程、油量、IO 状态、报警附加信息等）不解析：`src/jt1078/session.rs:314`。 | 解析附加信息项并入库、展示。 | 带附加信息的样本报文单测 | 设备 |
| 7.9 | 没有调用方的代码 | `build_platform_rsa`（`0x8A00`）、`build_set_circular_area`（`0x8600`）、`build_driving_record_upload`（`0x8700`）、`build_query_terminal_properties`（`0x8107`）：`src/jt1078/command.rs:562`–`600`；`parse_attribute_report` 只被测试引用：`src/jt1078/response_parser.rs:178`。 | 补上调用方，或删除。 | `cargo test` 无死代码警告 | — |
| 7.10 | 目标版本 | 同一条指令在 2013 与 2019 两版里编号不同（围栏、位置跟踪等）。 | 用户确认终端遵循的版本，写进 `src/jt1078/mod.rs`，此后「按标准」都以它为准。 | — | 决定 |
| 7.11 | 真机验收 | 台账 D2：`0x0802` 的 2011/2019 变体、`0x8100` 鉴权码、`0x8201` 字段、与真实终端对讲。 | 有终端后做。 | D2 关闭 | 真机 |

### 阶段八：平台能力

| 编号 | 事项 | 现状（代码位置） | 要做什么 | 验收 | 标记 |
|---|---|---|---|---|---|
| 8.1 | 云端录像没有保留策略 | 清理任务只覆盖审计日志、系统日志、定时截图：`src/lib.rs:687`–`749`。`db::cloud_record::delete_before_time` 没有调用方：`src/db/cloud_record.rs:588`；通道目录里的 `record_save_days` 只存库和回显：`src/db/device.rs:106`。没有录像占用统计，只有宿主 `df`。 | 按保留天数/磁盘水位清理录像文件（经 ZLM `deleteRecordDirectory`）与 `gb_cloud_record` 行，ZIP 与 `.cloud-record-cache` 一并清；提供录像占用统计。默认关闭。 | 单测（只删过期）；三方言；重启后继续 | 决定（默认值） |
| 8.2 | 没有内置 TLS，也没有 HTTPS 部署说明 | `src/lib.rs:1408` 明文监听；`Cargo.toml:69` 只有 reqwest 的 rustls；部署指南没有反向代理一节。 | 二选一：内置 TLS（证书配置与重载）；或只写反向代理指南（WebSocket、`/zlm` 代理、SIP 不走 TLS）。 | 前端、WS、Swagger 经 HTTPS 可用 | 决定 |
| 8.3 | 手工收流端口不落库（B51） | `POST /api/rtp/receive/open`（`src/handlers/rtp_control.rs:39`）允许任意流名、不落任何记录；重启对账（`src/zlm/cleanup_queue.rs:373`）只认回放与下载的流名。 | 落库并禁止与直播流同名，之后把直播端口纳入对账；或保持现状只写文档。 | 重启后对账不再误关手工端口 | 决定 契约 |
| 8.4 | `[map]` 配置段是死配置 | `config/application.toml:232`–`242` 的 5 个键在 `MapConfig`（`src/config.rs:586`）里不存在，结构体里的 5 个字段没有任何代码读；`GET /api/server/map/config` 恒回 `[]`：`src/handlers/server.rs:1431`。 | 接上（瓦片代理、中心点、缩放），或删掉配置段与端点。 | 配置改了界面上看得到 | 决定 契约 |
| 8.5 | 回成功但不做事的接口 | `GET /api/server/media_server/record/check` 不探测端口：`src/handlers/server.rs:1701`；`GET /api/system/online-users` 用 WS 连接数拼出 `ws-user-{i}`：`src/handlers/system.rs:125`；`POST /api/talk/ack` 只打日志：`src/handlers/talk.rs:287`；`cloud/record/task/add`、`list` 写进 `gb_cloud_record_task` 的行没有工作进程消费：`src/handlers/stub.rs:2319`–`2435`；`cloud/record/seek`、`speed` 不调 ZLM/SIP：`src/handlers/stub.rs:2245`–`2302`；通用通道列表的 `hasRecordPlan`、`civilCode`、`parentDeviceId`、`plan_id`、`has_link` 被忽略：`src/handlers/stub.rs:237`；设备离线时 `firmware` 恒为 null：`src/handlers/device_stub.rs:802`；`device_sync` 的 `totalPackets` 恒为 null：`src/handlers/device_stub.rs:409`。 | 逐个补齐，或在 OpenAPI 里标明占位。 | 每个：有行为测试或文档标明 | 决定 |
| 8.6 | 只回显、不生效的配置 | `cluster.enabled` 只在 `src/lib.rs:1114` 被拷贝；`sip.username`、`sip.charset`、`zlm.stream_timeout`、`zlm.hook_enabled` 只被序列化进配置接口：`src/handlers/server.rs:1006`、`:1030`。 | 接上或删掉。 | 配置项要么生效、要么不存在 | 决定 契约 |
| 8.7 | `StateStore` 里的阻塞锁 | `block_in_place`：`src/state_store.rs:19`、`:24`、`:33`、`:578`、`:732`、`:740`、`:1062`、`:1088`。B68 修掉了目录同步那一处，这里还有同样的「阻塞锁跨 await」风险。 | 改成 `try_lock` 加后台任务，或异步锁。 | 单测；全量 Playwright 无挂起 | — |
| 8.8 | 非 Linux 平台的系统负载 | `read_load_average()` 在 macOS/Windows 返回 `None`：`src/handlers/server.rs:410`，控制台「系统负载」面板走兜底。 | 确认部署目标后决定是否补。 | — | 决定 |

### 阶段九：有接口没界面的功能

来源：后端 439 条带 OpenAPI 注解的端点与 `web/src` 里全部路径字面量逐条比对，249 条没有任何
前端文件引用；逐条看过之后，下表是真缺口。其余按设计只供程序调用，不列为缺口：健康检查
`/api/health`、`/api/ready`、`/metrics`、诊断 `/api/test/*`、ZLM hook 与 `/zlm/{id}/*` 代理、
`/api/ws`、`/api/rpc`、SY 定制 `/api/sy/*`、对讲第二族 `talk/invite|ack|bye|status`、兼容族的
回放/对讲/广播 11 条与查询 12 条、`server/config|version|stream/all|shutdown`、`user/all`、
`convertStop`；收流端口 13 条见 8.3。

| 编号 | 事项 | 现状（代码位置） | 要做什么 | 验收 | 标记 |
|---|---|---|---|---|---|
| 9.1 | 角色增删 | `POST /api/role/add`、`DELETE /api/role/delete`：`src/handlers/role.rs:23`、`:82`；前端只用了 `/api/role/all`（`web/src/api/user.ts`）。 | 角色页加新增与删除，仍走后端的 `authz::require_admin`。 | Playwright：管理员可增删、普通用户被拒 | — |
| 9.2 | 级联目录与通道分配 | `/api/platform/channel/` 下的 `list`、`push`、`add`、`device/add`、`device/remove`、`remove`、`custom/update`：`src/handlers/platform.rs:443`–`1996`；`catalog/add`、`catalog/edit`、`info/{id}`：`:2107`–`2273`。`web/src/api/platform.ts` 的 `getPlatformOne`、`getPlatformServerConfig`、`addPlatformCatalog`、`editPlatformCatalog` 已定义但没有视图调用。 | 平台页加通道分配与目录维护。 | 模拟上级平台完成通道推送 | — |
| 9.3 | 通道加入业务分组/行政区划 | `/api/common/channel/region/*`、`group/*` 的 `add`、`delete`、`device/add`、`device/delete` 共 8 条：`src/handlers/common_channel.rs:870`–`1158`。 | 通道列表加「加入分组/行政区划」。 | Playwright 覆盖 | — |
| 9.4 | JT1078 终端指令 | 47 条：`src/handlers/jt1078.rs:513`–`2904`、`src/handlers/jt1078_extra.rs:143`–`1310`（点播、回放、云台、雨刷、补光灯、终端参数、文本、电话回拨、终端控制、拍录、对讲、临时定位、报警确认、围栏）。`web/src/api/jtDevice.ts` 只有终端与通道增删改查、区域、路线。 | JT1078 页补指令面板，视频接到现有播放器。先做阶段七。 | Playwright 覆盖；播放经模拟终端 | 依赖 7 |
| 9.5 | 移动位置 | `/api/position/latest`、`history/{device_id}`、`realtime/{device_id}`、`subscribe/{device_id}`：`src/handlers/position.rs:134`–`361`。 | 轨迹页或地图上的位置与订阅。 | 模拟设备上报后可见 | — |
| 9.6 | 设备配置查询与设置 | `/api/device/config/query`、`update`、`query/basicParam`、`query/videoParamOpt`、`query/svacEncodeConfig`、`query/svacDecodeConfig`、`set/basicParam`、`set/videoParamOpt`：`src/handlers/device_control.rs:575`–`1935`；前端只调了 `config/query/{deviceId}/BasicParam`。 | 设备配置页分项查询与下发，按 B14 的口径区分「已保存 / 已发送 / 设备已执行 / 未确认」。 | 模拟器应答的四态各有用例 | 真机 |
| 9.7 | 设备控制 | `/api/device/control/` 下的 `ptz`、`preset`、`reboot`、`teleboot`、`reset_alarm`、`i_frame`、`home_position`、`drag_zoom/*`：`src/handlers/device_control.rs:53`–`1424`；批量控制 `POST /api/device/batch/control`：`src/handlers/device_batch.rs:152`；保活与注册统计：`src/handlers/device.rs:248`、`:300`。 | 设备页补这些控制与两张统计。 | Playwright 覆盖 | 真机 |
| 9.8 | 云台扩展（预置位、巡航、扫描等） | 通用通道前段 23 条：`src/handlers/common_channel.rs:1988`–`2976`、`:4236`–`4372`；旧版 `/api/front-end/*` 21 条：`src/handlers/front_end.rs:300`–`1425`、`src/handlers/parity_extras.rs:253`。 | 云台面板补预置位（B64 已修后端）、巡航、扫描、看守位；两套接口是否都保留另行决定。 | Playwright 覆盖 | 决定 契约 |
| 9.9 | 录像下载 | `/api/gb_record/download/` 下的 `start`、`file`、`stop`、`progress`：`src/handlers/playback.rs:2969`–`3468`；云录像 `zip`、`download/{id}`：`src/handlers/cloud_record_extra.rs:637`、`:765`。 | 设备录像查询结果加下载、进度与取消；云录像列表加打包下载。 | 下载经模拟设备可完成 | 真机 |
| 9.10 | 报警清除 | `DELETE /api/alarm/batch`、`DELETE /api/alarm/device/{device_id}`：`src/handlers/alarm.rs:460`、`:614`。 | 报警页加按设备与批量清除。 | Playwright 覆盖 | — |
| 9.11 | 行政区划编码/父节点异常 | `civilcode/list`、`civilCode/unusual/list`、`parent/unusual/list`、两处 `unusual/clear`、`parent/list`：`src/handlers/common_channel.rs:635`–`805`。 | 通道页加异常清单与修正入口。 | Playwright 覆盖 | — |
| 9.12 | 数字通道的两级树 | `Parental=1` 的通道，界面是平铺列表加差异提示；`sub_channels` 接口已有：`src/handlers/device_stub.rs:1166`。 | 是否在界面上显示成两级树由用户定。 | — | 决定 |
| 9.13 | 电子地图标注 | `/api/common/channel/map/list`、`save-level`、`reset-level`、`thin/*` 共 7 条：`src/handlers/common_channel.rs:1354`–`1736`；瓦片代理：`src/handlers/parity_extras.rs:196`、`:223`；`model-icon/list`：`src/handlers/server.rs:2155`。电子地图页现在只用区域树与通道列表。 | 标注、分级显示、抽稀。 | Playwright 覆盖 | 依赖 8.4 |
| 9.14 | 前端死代码 | `deleteStreamProxyByAppStream`（`web/src/api/streamProxy.ts:145`）调用的 `/api/proxy/del` 后端没有这条路由，也没有调用方。 | 删掉，或改到现有删除接口。 | `npm run build` 通过 | — |

### 阶段十：国标与 JT808 的新增标准命令

| 编号 | 事项 | 现状（代码位置） | 要做什么 | 验收 | 标记 |
|---|---|---|---|---|---|
| 10.1 | JT808：标准里有、代码里没有的消息 | `src/jt1078` 里没有这些字面量：`0x0003` 终端注销、`0x0004` 查询服务器时间应答、`0x0005` 终端补传分包请求、`0x8003` 补传分包请求、`0x8004` 查询服务器时间、`0x8005` 下发终端升级包、`0x0103`/`0x0105`/`0x0108` 三条通知、`0x0704` 定位数据批量上传、`0x0705` CAN 总线数据上传、`0x0800` 多媒体事件信息上传、`0x8204` 链路检测、`0x8608` 查询区域或线路数据、`0x8900`/`0x0900` 透传、1078 的 `0x9105`/`0x9106`、`0x9206`/`0x9207`。 | 第一步按标准原文逐条复核这张单子（名称以原文为准），再按用户选定的范围加。 | 每条有报文单测 | 设备 决定 |
| 10.2 | 国标：标准里有、代码里没有的命令 | `src/sip`、`src/handlers` 里没有出现：`DeviceUpgrade`（设备软件升级）、`CrossCatalog`（跨域目录查询）、三类订阅的状态通知（`CatalogSubscriptionStatus`、`MobilePositionSubscriptionStatus`、`AlarmSubscriptionStatus`）、`Format`（格式化）、`PTZ3D` / `GotoPresetPrecise` / `PTZPosition`（2022 版）、`ToursQuery` / `PatternsQuery`、查询类的 `RecordDistribution` / `EventConfig` / `HostInfo` / `LocalStorage` / `SecurityInfo` / `ImageSetting` / `GPSSetting`、通知类的 `MediaStatus` / `Invalidate`、`FileFtpDownload` / `ConfigImage`。已有的控制子命令：PTZCmd、TeleBoot、RecordCmd、GuardCmd、AlarmCmd、IFrameCmd、DragZoomIn/Out、HomePosition。 | 先按 GB/T 28181-2016 / 2022 的命令集逐条复核这张单子，再按用户选定的范围补。 | 每条有模拟器应答的用例 | 设备 决定 |
| 10.3 | 语音广播与标准不符 | 语音广播的 INVITE 用的是点播那一套 SDP（`s=Play`、`m=video`、`a=recvonly`），等于让设备向平台再推一路流；按广播写的 `broadcast_sdp`（`src/sip/gb28181/sdp_builder.rs:302`）没有调用方，也没有发 `<Broadcast>` 通知：`src/sip/server.rs:7672`。 | 先定要不要做成标准的「平台向设备播语音」（需要平台一侧的音频上行发送方）；要做则补通知、改 SDP、接音频。 | 模拟设备收到音频 | 设备 决定 契约 |
| 10.4 | 订阅通知与目录事件 | 收到的 NOTIFY 只处理目录，其余（移动位置、报警）只打 debug 日志：`src/sip/server.rs:5085`、`:5172`；目录 Notify 里的 `<Event>`（ON/OFF/ADD/DEL/UPDATE/MOVE/VLOST/DEFECT）不解析，整条 Item 照常入库；`NotifyDispatcher`（`src/sip/gb28181/subscription_lifecycle.rs:175`）没有调用方；`parse_response` 的返回值被丢弃：`src/sip/server.rs:3133`。 | 按标准核对订阅通知走 NOTIFY 还是 MESSAGE，两种都收；处理 DEL / MOVE / VLOST 事件；删掉或接上没有调用方的代码。 | 模拟器发 NOTIFY 后状态与目录变化正确 | 设备 |

### 阶段十一：多节点归属

| 编号 | 事项 | 现状（代码位置） | 要做什么 | 验收 | 标记 |
|---|---|---|---|---|---|
| 11.1 | 跨节点状态没接线 | `set_state_store` 在 `src/scheduler/record_plan.rs:268`、`src/sip/server.rs:1316`、`src/sip/gb28181/playback_session.rs:118`、`src/sip/gb28181/cascade_forward.rs:117`、`src/sip/gb28181/invite_session.rs:453` 都有定义，但 `src/lib.rs` 从不调用（只有测试）；Redis 键 `gb:device:online:*`、`gb:stream:*`、`gb:invite:*`、`gb:position:*`、`gb:sendrtp:*`、`gb:jt:*` 从不写入。`GET /api/system/stats` 读这些键，在线/流/回放/终端数恒为 0：`src/handlers/system.rs:53`。 | 启动时按配置接上，或让统计接口改读真实来源。 | 两个实例共享 Redis 时统计一致 | — |
| 11.2 | RPC 只有一条 | 只注册了 `WsBroadcastHandler`：`src/lib.rs:1162`；`gb:rpc:inbox:{node_id}` 流只写不读：`src/rpc.rs`。 | 补 inbox 消费循环，或去掉写入。 | 跨实例 WS 事件可达 | — |
| 11.3 | 媒体节点选择只在两处 | 按负载选节点只走 `AppState::get_zlm_client_auto`（`src/lib.rs:1451`），调用方只有 `src/handlers/stream.rs:1068`、`:1270` 与 `src/handlers/common_channel.rs:1315`；直播、回放、下载、WebRTC、JT1078 都直接用首个 ZLM：`src/handlers/play.rs:398`、`playback.rs:2917`、`webrtc.rs:69`、`jt1078.rs:979`。没有「流 → 节点」映射，ZLM hook 不知道回到哪个实例。 | 流会话记录节点，hook 按节点路由，查流时按映射取客户端。 | 两个 ZLM 都被用到，hook 各自可达 | — |
| 11.4 | 没有主节点与任务归属 | `single_node_mode` 门控回放恢复（`src/playback_recovery.rs:204`、`:488`）、孤儿端口对账（`src/zlm/cleanup_queue.rs:392`）、端口回收（`src/sip/server.rs:9081`），多节点时这些都不跑；SIP 对话、待应答请求、订阅、JT 会话、SSRC 分配都在进程内存；节点退出只清 Redis 键，没有接管；SQL 表 `gb_cluster_node` 没有运行期使用者。 | 先定设计（租约/分布式锁、单主热备，或按设备分片），再实现。部署指南 §5.2 与 §9.4 列着这些缺口。 | — | 决定 |
| 11.5 | 多节点验收 | 两个后端实例 + 共享 PostgreSQL/Redis + 两个 ZLM 的完整拓扑没有跑过。 | 注册、点播、回放重启恢复、节点宕机接管。 | 全链路脚本 | 真机 |

### 阶段之外：不在五个阶段里，但还没做完

- **真机验收**（D1、D2、D3）：设备有但没在真机上验过的——401/407 摘要的边界组合、目录分页、
  TCP-PASSIVE 的 `connectRtpServer`、ConfigDownload 的类型、各类控制命令、回放与下载、
  对讲与广播、设备主动 BYE 与心跳超时、WebRTC 跨设备；JT1078 见 7.11；对讲音频的
  G.711A 互通、时间戳/抖动、回声、长时通话内存。
- **只经模拟器验证的对设备改动**：B59（下载 `s=Download`）、B60（TCP 的 Via/Contact）、
  B64（`PresetQuery`）、B65（报警订阅）；B1、B14 的真机复验；B45 的真机待验。
- **B46**：TCP 信令对话重试要等设备重连（需真机）；完整路由集只在隔了 SIP 代理时有区别。
- **B30**：多方言二进制上的真机复验、Linux Compose 三方言整体验收没跑；方言冒烟的 CI 任务
  从没在 GitHub Actions 上跑过。
- **B68**：2026-12-02 那一轮后端整体挂死的根因未确认（隐患已修）。
- **B47**：x99 没有部署。仓库侧已修，步骤在部署指南 1.9.1，由用户执行。
- **E7**：容器下的 WebRTC、真机局域网可达性、目标 Linux Compose 部署没验收；MySQL/SQLite 的
  容器媒体拓扑没整跑。
- **E4、E6**：CI 保持关闭；开发机 ZLM 地址偶发请求失败。
- **A3**：`/api/v1/*` 范围外（缺对接方契约）。**C8**：`hasAudio` 的语义待真实流确认。
- **SY 字段级对齐**、**JT1078 双向对讲的音频下行**：对接方/终端到位后做。
- **配置默认值**：`jt1078.retransmit_hook_url` 默认指向本机一个不存在的路由
  `/api/jt1078/retransmit`（`config/application.toml:268`）；改成默认不发，或补上接收端。
- **两条待真机核对的观察**：模拟器对 MESSAGE 查询不回 200 OK；平台发出的 SUBSCRIBE 带
  MANSCDP `<Query>` 正文（详见台账顶部）。

### 待用户决定的事项（汇总）

1. B51 手工收流端口落库（8.3）。
2. `Parental=1` 数字通道的两级树（9.12）。
3. 多节点归属的设计（11.4）。
4. 60000 媒体监听的去留（7.6）。
5. JT/T 808 的目标版本（7.10）与新增命令的范围（10.1）。
6. TLS：内置还是反向代理（8.2）。
7. 录像保留的默认值与触发方式（8.1）。
8. 回成功不做事的接口、`[map]` 配置、只回显的配置怎么处理（8.4–8.6）。
9. 两套云台接口是否都保留（9.8）。
10. 语音广播要不要做成标准的「平台向设备播语音」（10.3）。
11. `retransmit_hook_url` 的默认值（见「阶段之外」）。
12. x99 部署、打 tag、合并 `main`、开 CI——各需单独的指令。

### 建议顺序

先做阶段九（界面缺口，不需要硬件、不改设备可见的行为；其中 9.4 等阶段七），再做阶段七与
阶段十（标准缺项，对设备可见，需要真机配合），然后阶段八里做法明确的部分（8.7 等），
多节点（阶段十一）等设计定了再开始。顺序由用户定，每个阶段开始前先确认。

## 2026-11-14 范围调整

用户要求完成此前延期的功能，真机验证继续延期。依次推进回放跨重启恢复、
回放及级联异常时序，以及已列出的其他非真机功能；使用本地模拟设备、实际 ZLM
和相关数据库验证。涉及外部对接契约或真实终端才能确认的结论须单独标明，
不得把模拟验证记作真机验收。下方 2026-11-08 的延期决定已由本节更新。

## 2026-11-08 范围调整

用户确认本版优先完成：① TCP 注册应答与连接代次绑定；② GB28181 真机核心闭环
（注册、目录、直播与停止、录像及至少一项控制）；③ 最终代码、三数据库相关路径、
浏览器和目标部署验收。真实设备稍后提供，无法提前将真机项记为通过。
执行记录和核心闭环清单见 `V2_FINAL_ACCEPTANCE.md`。

延期至后续版本：回放跨重启对话重建与自动重试；回放及级联剩余极端异常时序；
真机扩展场景（目录分页、主动 BYE、心跳异常、完整控制命令及回放）；JT1078 真终端、
真实音频对讲、SY 字段级对接与 API Key 对外分发流程。保留现有实现与未验证状态，
已发现的安全问题仍须处理；延期不表示对应能力已完成。以下原始路线图保留作历史
范围参考，与本节冲突时以本节为准。

> 状态：建议执行顺序。基线为 `v2.0` 分支 `6de11db`（2026-10-17）。
> 本文定义版本范围和验收证据；具体实现以每项设计、代码与测试结果为准。

## 版本目标

让设备接入、点播、录像和控制操作形成**可确认结果、可定位故障、可重复验收**的闭环。保留当前分工：浏览器业务 HTTP 请求进入 GBServer；GBServer 调用 ZLM 管理接口获取流状态并控制流；浏览器使用 GBServer 返回的地址直接访问 ZLM 媒体流（FLV/HLS/WS/WebRTC）。录像下载与缩略图继续由 GBServer 提供。`/zlm/{media_server_id}/{path}` 是受鉴权保护的管理代理，不作为浏览器媒体流入口。

当前后端、前端包版本与 SIP `User-Agent` 已统一为 `2.0.0`，开发环境绝对 `/api` 路径已代理到后端（`6de11db`）。这只确认代码与构建，不代表 2.0 功能已验收。

## 范围与优先级

| 类别 | 2.0.0 范围 | 进入条件 |
|---|---|---|
| 必交付 | B1 播放收流修正、录像重试与新产物验收、B14 设备命令结果、A2 管理员诊断、A1 SY 契约端点、GB28181 核心闭环复验 | 随 M1–M4 完成，不以旧测试报告代替 |
| 随核心修正 | C8 音频标志、C9 收藏删除文档/契约差异 | 先复现或确认语义，再做最小修正 |
| 条件性 | JT1078 真终端与对讲 | 需要可用硬件 |
| 范围外 | 外部签名协议 `/api/v1/*`、与本版目标无关的大规模重构 | 另立设计和迭代 |

本版不为未取得设备或对接契约的项目虚设完成日期。M0 是所有工作的基线；M1 与 M2 按顺序处理共用的 SIP/媒体路径；M3 可以在 M1 稳定后推进；M4 以实际运行证据收口。

## 实施顺序

### M0：建立可复现基线

**任务**

- 在 `v2.0` 上记录后端单测、前端构建、关键 E2E 的实际结果及所用数据库、ZLM、设备或 Mock；只把本轮结果写进 `STATUS.md`。
- 核对 `OPEN_ISSUES.md` 与路由表的差异。C9 所称“收藏删除 GET 必然 405”与当前已注册的 GET handler 不一致，须用路由测试或实际请求确认后修正文档。
- 检查开发与生产环境的业务 API、缩略图、日志导出、录像下载均到 GBServer；检查 ZLM 的流地址和 WebRTC ICE 在目标部署拓扑下可达。

**完成条件**：有可复现的环境与命令记录；每个结论标明静态检查、自动化测试、实际运行三类证据中的哪几类已具备。基线失败先登记，不把历史通过数当作当前通过。

### M1：媒体与录像可靠性（首个功能迭代）

**任务**

- 修正 B1：普通点播已经等到 ZLM 媒体就绪时，不再因设备 SDP 端口与 ZLM RTP 端口不同触发无效 `connectRtpServer`；TCP-PASSIVE 保留必需的主动连接，失败时精确清理 RTP Server 和 `StreamType::Play` 会话。
- 为录像计划启动重试补定向测试：仅流尚未出现时在固定预算内重试；不可恢复错误立即失败；“已在录制”保持幂等。
- 重写 `cloudRecord` E2E 的成功判据：只接受本次计划产生的新录像文件及数据库记录，不把历史录像、HTTP 200 或固定短等待当作成功。
- 运行中监测后端、ZLM 和 Mock 的存活；依赖进程退出时报环境故障并保留诊断信息。

**完成条件**：定向 Rust 测试、`cloudRecord` E2E 和目标 ZLM 运行场景通过；能证明 SDP 端口不一致但媒体已就绪时播放不中断，也能证明本轮新 MP4 落库。详细设计见 `superpowers/specs/2026-09-19-media-recording-reliability-design.md`；现有未跟踪实施计划须先按当前代码复核，再用于执行。

### M2：设备命令结果闭环

**任务**

- 修正 B14：解析设备返回的 `DeviceControl` `<Response>`，并核对 `ConfigDownload` 查询所对应的 `DeviceConfig` 应答是否正确进入现有等待路径。按设备、命令类型及 SN/请求上下文匹配，不能让迟到应答完成新一代请求。
- 明确四种状态：**平台配置已保存**、**SIP 消息已发送**、**设备返回执行结果**、**结果未确认（超时或缺失）**。例如传输模式接口目前先更新数据库再下发 SIP，`sipSent=true` 不能解释为设备执行成功；控制与配置页面必须按实际证据展示状态。
- 复核 C8 的 `hasAudio` 来源，以真实流媒体信息和设备目录字段的语义划清边界；修正明显错误的前端展示。

**完成条件**：应答成功、失败、重复、迟到和超时有自动化覆盖；至少一台真实 GB28181 设备验证传输模式或控制命令的请求与结果闭环。真机未覆盖的命令单列为“未验证”；发送成功、SIP 200 与设备 `Result=OK` 在 API/页面中不能混用。

### M3：受控运维能力

**任务**

- 完成 A2：管理员可读取有界、脱敏的最近 ZLM Hook 摘要与 Redis/StateStore 连通性诊断；所有新管理端点调用 `authz::require_admin`。
- 让媒体节点、流状态、录像故障能从 GBServer 的接口、日志或页面定位到具体节点与流；不向浏览器暴露 ZLM secret、Redis 密码或完整 Hook 载荷。
- API Key 管理界面不作为 2.0.0 发布门禁：后端接口已存在，但仍需确认创建、撤销、过期展示和操作者权限的实际管理场景；确认后可追加独立工作项。

**完成条件**：管理员、普通用户、未登录三类权限结果经过测试；ZLM/Redis 不可用时返回可诊断且不泄密的结果；真实故障演练能定位原因。

### M4：集成验收与发布门禁

**任务**

- 在真实 GB28181 设备上复验注册/注销、目录同步、点播与停止、回放、录像、命令应答，以及分页目录、主动 BYE、心跳超时等边界场景。
- 覆盖 SQLite、PostgreSQL、MySQL 的改动相关路径；运行后端测试、前端构建、关键 Playwright 用例和生产部署冒烟。
- 用本轮证据更新 `STATUS.md` 与 `OPEN_ISSUES.md`，明确哪些功能只有 Mock 证据、哪些已有真机证据；核对对外版本显示均为 `2.0.0`。

**完成条件**：核心 GB28181 直播、录像、控制闭环有静态、自动化和真实运行三层证据；阻断性缺陷关闭，剩余限制在发布说明中逐项列明。是否打标签与发布另行决定。

## 可执行工作包

| 顺序 | 工作包 | 交付与最小验收证据 | 前置 |
|---|---|---|---|
| 0 | 基线与契约核对 | 当前测试结果、环境版本、C9 路由实测、业务 API 与媒体地址流向图 | 无 |
| 1 | 播放收流 B1 | 普通流不再无效回连；TCP-PASSIVE 失败无 RTP/SIP 残留；定向测试及 ZLM 日志 | 0 |
| 2 | 录像 B2/B5 | 重试边界单测；E2E 留下本轮计划 ID、流 ID、新 MP4 记录 ID 与文件证据 | 1 |
| 3 | 命令结果 B14 | 请求/应答关联、拒绝与超时语义、页面状态；Mock 测试和真机回执 | 0、1 |
| 4 | 运维诊断 A2 | 管理员可查脱敏 Hook/Redis 状态；401/403 与故障注入结果 | 0 |
| 5 | 发布验收 | 三方言相关路径、浏览器播放/录像、真机控制和文档状态同步 | 1–4 |

每个工作包应独立提交。若因设备或环境缺失无法运行验收，用“未验证”记录缺口、复现条件与影响范围，不能把未执行写成通过。实施前应审阅对应设计和计划。

| 阶段 | 设计 | 当前实施计划 |
|---|---|---|
| M0 / M4 基线与发布门禁 | 本路线图 | `superpowers/plans/2026-10-17-v2-release-validation.md` |
| M1 媒体与录像 | `superpowers/specs/2026-09-19-media-recording-reliability-design.md` | `superpowers/plans/2026-10-17-v2-media-reliability.md` |
| M2 设备命令结果 | `superpowers/specs/2026-10-17-v2-device-command-result-design.md` | `superpowers/plans/2026-10-17-v2-device-command-result.md` |
| M3 管理员诊断 | `superpowers/specs/2026-10-17-v2-admin-diagnostics-design.md` | `superpowers/plans/2026-10-17-v2-admin-diagnostics.md` |

## 发布判定

1. **代码与自动化**：`cargo fmt --check`、`cargo test --no-fail-fast`、前端 `npm run build` 通过；MySQL/PostgreSQL 的改动相关路径至少编译并在可用实例上运行。关键 Playwright 用例包含直播、云录像、设备控制；全量结果及跳过原因留档。
2. **媒体与浏览器**：在目标部署拓扑下，从 GBServer 发起点播，ZLM 实际收到 RTP，浏览器能持续拉取媒体并停止；WebRTC 的 SDP 协商与 ICE/媒体路径分别记录。ZLM 不可用、端口错误、设备拒绝等负向场景能定位到节点、流和请求。
3. **真机**：至少一台 GB28181 设备完成注册、目录、直播、停止、录像与一项控制命令的端到端流程；保留请求、设备应答、流/文件证据。回放及分页等未覆盖项逐项披露，不扩写为“全部真机通过”。
4. **契约与文档**：`/api/server/version`、系统信息、OpenAPI 版本显示 `2.0.0`；新增管理端点有权限和脱敏测试；`STATUS.md`、`OPEN_ISSUES.md` 与实际代码/验证一致。任何未关闭的阻断性缺陷均不得标记版本完成。

## 条件性工作与本版范围外

- **API Key 管理界面**：后端 7 条端点本就完整，现补上前端管理页
  （`/#/apiKey`）与过期记录清理（C4）。页面只展示掩码，真实密钥仅在新增/重置时
  出现一次 —— 密钥的对外分发方式（谁申请、谁保管、怎么轮换）仍需与实际对接方
  约定后才能算闭环。
- **JT1078 真终端（C3、D2）与真实对讲互通（D3）**：设备可用时纳入专项联调，修正固定注册鉴权码、`0x0102` 语义及音频问题；若没有真终端/音频设备，本版不能宣称这些能力已通过真实设备验收，也不以 Mock 通过替代。
- **SY 定制接口（A1）**：契约清单 10 条端点已按「复用已有实现、只加前缀别名」补齐
  （`src/handlers/sy_contract.rs`），`/api/sy/*` 由 13 条增至 23 条，全部可路由且受
  鉴权保护。对接方的请求/响应契约与验收样例仍未取得，因此**字段级对齐仍未验证**；
  现有等价能力已复用，未盲目新增别名逻辑。
- **外部签名协议 `/api/v1/*`（A3）**：保持范围外；它需要独立鉴权与契约设计。
- **大规模代码债清理（C1/C2）**：仅在直接阻碍本路线图任务时顺带处理，不作为发布门禁。

## 工作项规则

每个功能项先写明接口/协议契约和失败语义，再实施与定向测试；涉及设备、ZLM、数据库或浏览器的行为，以相应真实运行记录作为最终证据。新管理接口统一使用 `ApiResult<T>`、`authz::require_admin` 与现有 OpenAPI 路由注册方式。更新状态时区分“代码已写”“测试通过”“目标环境已验证”。
