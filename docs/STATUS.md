# GBServer 当前状态

设备和通道实时状态查询支持返回 `Record` 录像状态；设备未上报时保持未知，不推断录像能力。

## 2026-12-02 阶段九首批

- 角色新增、删除与权限复验。报警页支持按设备清除，保留已有批量清除契约。
- 上级平台可维护目录和分配通道。管理员填写 20 位目录国标编码。升级前缺编码的目录保留在平台表单中，补填后对上级发布。模拟上级的主动推送和被动查询均收到手填目录编码和自定义通道 ID，取消共享后通道从目录移除。SIP 回归覆盖按自定义 ID 发起点播并关联到本地通道。模拟上级用一次 UDP 查询完整收齐 151 项目录，各分页回显请求的 SN 和相同的总数。
- 通道可以按通道或整台设备调整区划和分组。异常清单识别畸形区划编码和孤立父节点，修正时核对所属设备的目录。数字通道按 Parental=1 展开子通道，保留孤立通道。
- 地图接入最新位置、实时查询、历史轨迹与订阅。历史查询统一比较 SIP 的 T 分隔和数据库空格分隔时间。SIP 模拟设备实时应答与最新位置回读通过。
- 设备配置、控制、批量控制和注册与保活统计已接入。云台界面调用通用通道接口。两套既有 HTTP 路由仍保留，仓库内现有兼容用例可继续调用。通用入口已收到模拟设备返回的两条预置位。巡航、扫描通过同一套 8 字节编码下发，模拟器捕获并核对了报文字节。
- 设备录像使用检索对应的设备和通道执行下载，支持查看进度、重试查询和取消。模拟设备与真实 ZLM 产出 58,877 字节 MP4。云录像批量打包使用数字主键，浏览器收到 133,862 字节的有效 ZIP。
- Rust 全量 1,371 通过、37 忽略。SQLite、PostgreSQL 和 MySQL API 冒烟各 104 通过、1 个指向不可用 RTSP 源的拉流用例失败、1 个无告警数据跳过。三种数据库均验证了含旧版目录表的库升级时保留原目录，以及目录编码增改、自定义 ID 清空、归属异常和混合时间格式的轨迹筛选。
- Playwright 全量 114 通过，包含真实 ZLM 的 WebRTC ICE 连接与浏览器视频解码。前端生产构建、Rust 格式和补丁空白检查均通过。
- JT1078 面板 9.4、地图标注 9.13 分别等待阶段七和 8.4。国标设备控制、移动位置通知和设备录像下载仍按路线图保留真机或协议验收项。

## 2.0.0 当前验证增量（2026-10-18，`v2.0`）

此节仅记录本轮实际证据；下方 2026-09-19 的规模和真机数据是历史快照。

2026-12-02：阶段六——把半成品功能做完整（提交 `57940c1`、`02e6329`、`5b33247`、`0eb860a`、`348a4cf`，另加门禁里修掉的两处
`dbd73da`（B68）与 `0c247af`（B69），连同文档提交 `fac2d05`；已于 2026-12-02 按用户要求
推送到 `origin`）。
盘点时对照代码、接口与界面列出了全部缺口，分成六个阶段；这是第一个，只收「功能写了一半、
界面上用不了」的五项。其余工作（阶段七至十一：JT1078 按标准补齐、平台能力、界面缺口、新增
标准命令、多节点归属）逐项列在 [`ROADMAP_2.0.md`](ROADMAP_2.0.md) 顶部。

* **录像计划的定时截图（B63）**：`gb_record_plan.snap` 此前只存库，没有任何代码读它。调度器
  在每轮 tick 末尾给开了截图的录像取一帧（`getSnap`，流就是正在录的那一路），按
  `{snapshot_dir}/timed/{设备}_{通道}/{YYYYMMDD}/{HHMMSS}.jpg` 归档；第一帧在录像
  起来后的下一轮，之后每 `server.timed_snapshot_interval_secs`（默认 300，夹在 10 秒 … 1 天），
  抓取失败一分钟后再试、不影响录像。两个新接口：按天列出、按时刻读回（`?token=` 鉴权，
  时刻戳必须是 14 位数字）；回放页加「定时截图」卡片（检索时一并刷新，日期可改，点开预览）。
  `server.timed_snapshot_retention_days`（默认 30）随日志保留清理任务整目录删过期日期。
* **标准预置位查询（B64）**：`/api/front-end/preset/query` 此前发厂商私有的
  `<PTZCmd Query="PresetList"/>`、不解析应答、`data` 恒为空。现在发 `PresetQuery`
  （`DeviceID` 填被查询的通道），登记等待项后等设备应答（默认 5 秒，`timeoutSecs` 夹在
  1 … 15），解析 `PresetsInfo`；响应路由对 `PresetQuery` 额外核对**应答里的 `DeviceID` 是
  被查询的通道**（同设备两个通道先后查询时不串）。`code` 与 `data` 的形状不变，新增
  `sipSent` 与 `deviceResult.status`。**对设备可见的协议修正**，只经模拟器验证。
* **报警订阅与续订循环（B65）**：`/api/device/query/subscribe/alarm` 下发成功后把周期写进
  `gb_device.subscribe_cycle_for_alarm`（三个 init SQL 里早就有这一列，没人读）；`expires=0`
  退订；负数此前经 `as u32` 回绕成几十亿秒，现在拒绝。续订循环补上报警这一类，并修掉三处
  本来就有的毛病：续订成功后把到期时间推后一个周期（此前不推，会话停在「快到期」、每 30 秒
  重发）；`Expires` 用配置的周期（此前用剩余秒数）；周期只剩三分之一就续、至少提前 30 秒（此前只剩
  30 秒才续）；
  进程重启后 30 秒内按库里的周期**立刻**重新订阅（此前只登记、要等「该续订」才发第一条，
  3600 秒的周期就是重启后近一小时没有订阅）。目录与移动位置订阅走同一个循环，一并受益。
* **对讲面板（B66）**：`TalkPanel` 挂进「通道播放」对话框的云台面板；对话框 `destroy-on-close`，
  关闭即结束对讲。
* **分享（B67）**：令牌落库 `gb_play_share`（启动时建表，Unix 秒存时间，128 位随机数）；
  `share/start` 凭令牌转给 `play_start`（返回同一套播放地址），新增 `share/stop` 转给
  `play_stop`；`share/info` 带上设备与通道名称。前端新增 `/#/share` 落地页（免登录、不进
  后台布局，离开时凭令牌停流；同一标签页换 token 会重新校验）与对话框里的「生成链接」。
* **门禁里修掉的两处（B68 / B69）**：目录同步收齐后写库时，`CatalogSyncManager::handle_packet`
  拿着会话表（DashMap）的写锁去 `await` 数据库——DashMap 的锁是阻塞的，写库那几毫秒里同一
  分片上的读写（同一设备的第二个目录应答、9 秒后的超时收尾、同步状态查询）会把工作线程整个
  卡住。改成克隆快照、先放锁再写库，写库失败只给同一轮（同 SN）的会话标失败；回归用例占住
  唯一的数据库连接让写库等在取连接上、同时从另一个任务读会话，修前 2 秒超时失败、修后立刻
  读到，变异 3 处全红。`verify_inbound_cancel_runtime.py` 看到端口释放后立刻断言 BYE 的 200 OK，
  而平台先关端口再回 200，负载高时会抢跑；改成等 200。

证据（均为 **SIP 模拟器 + 真实 ZLMediaKit / 真实 PostgreSQL 16 / MySQL 8 / Redis，不是真机验收**）：

* 变异验证 **52 处全部变红**：定时截图 24、预置位 8、报警订阅 9、分享 8、目录会话锁修复 3。其中 2 处第一次
  因锚点不唯一被跳过、1 处变异后编不过，都换了锚点或写法补跑才红；定时截图的那 1 处是收尾核对
  日志时才发现没补跑，此前口头报的「49 / 49」少算了它。
* 真实 ZLM 运行时：新增 `verify_alarm_subscription_runtime.py`（隔离后端 + 模拟器，四步：
  订阅 60 秒 → 75 秒内收到续订且 `Expires: 60` → `kill -9` 重启、设备重新上线后一分钟内
  重新订阅 → `expires=0` 退订后 70 秒内再无 SUBSCRIBE）；既有回归脚本
  7 个全过（`verify_playback_restart_runtime.py`、`verify_media_loss_runtime.py`、
  `verify_inbound_cancel_runtime.py`、`smoke_local_tcp.py` 的 UDP / TCP-ACTIVE / TCP-PASSIVE 媒体断流
  与 HTTP 取消）与 `verify_cleanup_retry_runtime.py`；`inbound_cancel` 修了竞态（B69）后在最终二进制上
  连跑 3 次都过；报警订阅脚本在最终二进制上再跑一遍，四步仍全过。
* Rust 全量 `cargo test --no-fail-fast --locked`：31 个 target，**1367 通过 / 0 失败 / 37 忽略**（忽略的是 `#[ignore]` 的真实库用例，单独跑；在本轮
  门禁的提交上重跑，含目录会话锁修复新增的 2 条）。
  真实库专项 **11 个 target 25 条全过**（`postgres_jt1078` / `postgres_device_lookup` / `postgres_platform_channel` /
  `postgres_dialect_judgment`、`mysql_jt1078` / `mysql_catalog_channel` / `mysql_platform_channel` /
  `mysql_dialect_judgment`、`playback_recovery_store`，以及本轮新增的 `share_token_store` 与
  `alarm_subscription_store`——各在 PostgreSQL 与 MySQL 上各跑一遍）；lib 里的 6 条也过（首次启动自动
  建表 4 条：空库与中断后继续 × PostgreSQL / MySQL；序列同步 2 条）；真实 Redis 上的登录限流共享 1 条。
* 隔离三方言 API 冒烟：SQLite / PostgreSQL / MySQL 各 **104 项通过 / 1 项预期失败 / 1 项跳过**（`alarm/handle`，库里没有
  告警行），三方言的失败项一致——`proxy/start` 对必然失败的 RTSP 地址回 500（`DESCRIBE:401
  Unauthorized`，与阶段五相同）。环境：临时 SQLite 库、一次性 PostgreSQL 库、一次性 MySQL 容器
  （空库由后端首启建表）、临时 ZLM、Redis 15 号库；用户自己的实例没有被碰。
* 全量 Playwright：**100 / 100**（96 + 本轮新增 4 条：`timedSnapshot.spec.ts`、`presetQuery.spec.ts`、`talk.spec.ts`、
  `share.spec.ts`），最终一轮 4.6 分钟；`web/dist` 与提交一致（重新 `npm run build` 后产物分片名相同）
* 挂死记录：第三轮门禁的全量 Playwright 在末尾红了 2 条（98 / 100）：后端在 12:12:36 整体停止响应 42 秒
  ——日志停在目录同步的「Catalog sync complete」，之后模拟器的报警与心跳一个 200 OK 都没回，
  HTTP 也不响应，直到被 rig 杀掉。同一个未改动的二进制此后 6 轮全量都是 100 / 100，没有复现，
  线程栈没抓到；最终一轮的 Playwright 带了看门狗（后端活着却 4 秒不应答就 `sample`），没有触发。
  修掉的写锁隐患见上，根因未确认，台账 B68
* 门禁：clippy 相对已推送的 `512dc03`（322 条）**新增 0 条**，总数持平。本轮引入过 3 条（测试辅助函数多余的
  `mut`、只给测试用的访问器在非测试构建里是死代码、`== false`），已并入各自的提交；`cargo fmt --all -- --check` exit 0；`web/npm run build`
  （vue-tsc + vite）通过。

**仍未验证 / 未覆盖**：B64、B65 改变了设备收到的报文（PresetQuery；重启后与周期只剩三分之一时
的 SUBSCRIBE），只有模拟器证据，列入 D1；对讲的真实浏览器麦克风没有在自动化里验（这台机器的
无头 Chromium `getUserMedia` 一直挂起，端到端用例用合成音频流顶替采集，之后的重采样、
WebSocket 上行、后端转发到设备全部照常——模拟器收到了对讲音频 RTP）；分享令牌的创建仍是
公开端点（B53 的决定），知道设备与通道编号的人都能生成链接；定时截图的间隔最短 10 秒但
调度器一分钟一轮，实际粒度是一分钟；默认预算 5 秒的预置位查询没有单独用例（要等 5 秒），
用 0 与 1 秒两档钉住了夹取；续订循环的三处修正只有运行时脚本作证（循环在 `SipServer::run`
里，没有单元用例）；没有重跑 release 模式测试。B68 那次整体挂死的根因**没有确认**：修掉的
写锁隐患是真的，但单靠它解释不了 8 个工作线程在一秒内全停，线程栈也没抓到（见台账 B68）。

2026-12-01（晚）：阶段五——不需要硬件的剩余项（提交 `1d6c910`、`9bbad75`、`c84fab5`、`ba1a06b`、
`5baf633`、`a7990f4`、`a44b9c5`、`b5a3a0d`，连同文档提交 `0aa5874`；已于 2026-12-02 按用户要求
推送到 `origin`）。

* **平台端点的查询串 / 路径参数拒绝回契约信封（B57，`1d6c910`）**：`envelope_rejection_errors`
  从 SY 子树改挂到整棵受保护路由树的最里层，SY 子树不再单独挂。请求体超过 2 MB 的 413 仍由
  `JsonOrEnvelope` 负责。没有逐个改写 369 处 `Query<` / `Path<`。
* **JT1078 置离线的周期性兜底（B58，`9bbad75`）**：`cleanup_once` 只在会话被摘掉的那一刻判一次，
  判不成就没有第二次。manager 每 60 秒列出仍标在线的手机号，跳过本进程有会话的（只推流、不发
  会写库的报文的终端也在此列），其余按 `update_time`（现在减会话超时再减 30 秒宽限）再判一次。
  旧版本用本地墙钟写的行存的是几小时后的时刻，过了那几个小时自然过期——不需要数据订正，也
  不需要部署时区。`mark_terminal_offline_if_stale` 改为回报判不了的行（`OfflineOutcome`），
  由调用方决定怎么提示（摘除路径每次提示，兜底扫描每个进程只提示一次）。
* **录像下载写恢复日志（`c84fab5`）**：与回放同一条路——`prepare_download_invite` 先备好对话
  标识，开端口之前写日志行，200 OK 时推进到 `active` 并记下实际信令路由，媒体失败发 BYE，BYE
  发不出去时保留对话与日志行；`DownloadStartGuard` 收尾「设备已接受、下载会话尚未登记」期间被
  取消的请求。日志表加 `stream_type` 列（旧行按回放补默认值），会话终结的回调与媒体丢失路径认
  下载对话，启动时不为下载行预留 SSRC（它是常量），恢复循环把下载行重建成 `StreamType::Download`
  且不在回放管理器里建条目。恢复列表的行带 `streamType`，系统信息页按「回放 / 录像下载」区分。
* **录像下载 INVITE 的会话名（B59，`ba1a06b`）**：由 `s=Playback` 改为 `s=Download`
  （GB/T 28181-2016）。此前复用回放的 SDP 构造器，按 `s=` 分流的设备会把下载当回放处理；仓库
  里现成的 `download_sdp` 一直没人调用。**对设备可见的协议修正**，只经模拟器验证（模拟器日志
  里 INVITE 带 `s=Download`），列入 D1 的真机验收；部署指南 1.9.3 写了升级时要看什么。
* **出站请求走 TCP 时的 Via / Contact（B60，`5baf633`）**：设备以 TCP 注册时请求改走它的 TCP
  连接，但经 `send_request_to` / `send_request_to_with_route` 发出的报文原样不动，Via 仍写
  `SIP/2.0/UDP`、Contact 没有传输参数。受影响的请求：回放与下载 INVITE、对讲与语音广播的 INVITE/BYE、目录订阅 SUBSCRIBE、回放控制 INFO、录像查询 MESSAGE、平台心跳 MESSAGE、级联的点播 INVITE 与 MESSAGE、迟到 200 的 ACK 与 BYE、INVITE 被拒的 ACK。
  现在传输层在决定走 TCP 的那一刻由报文推导 TCP 形态，正文
  不动，不是按本级地址写的 Via / Contact 原样保留。级联模块只走 UDP，不受影响。
* **登录失败计数跨实例共享（B61，`a7990f4`）**：配了 Redis 时各实例读写同一份计数（固定窗口，
  INCR 与 EXPIRE 在一个事务里，登录成功 DEL）；没配或 Redis 不可达时回落到本进程的计数。契约
  不变（仍回 200 + 业务码）。
* **用例（B62，`5baf633`）**：`automatic_catalog_rejection_matches_reconnected_tcp_peer` 依赖全局
  TCP 路由表的「按 IP 兜底」，并行的另一个用例故意往表里塞一条同 IP 的假连接来压制兜底——阶段四
  的提交上在 `tcp` 过滤下 3/3 超时。`dialog_tag_tests` 里用到这张表的 8 个用例经一把模块级异步锁
  串行化。

证据（均为 **SIP 模拟器 + 真实 ZLMediaKit / 真实 PostgreSQL 16 / MySQL 8 / Redis，不是真机验收**）：

* 变异验证 **34 处：32 处变红，1 处存活后删掉了多余的判断，1 处存活并如实登记**。信封 1 处（2 条
  用例变红）；JT1078 7 处（6 处变红；存活的「活会话集合里还要判断会话没超时」说明那个判断多余，
  已删）；下载日志 14 处（13 处变红，每处都有具名的变红用例；存活的「启动时不跳过下载行的 SSRC
  预留」只差一条日志——下载 SSRC 以 2 开头，预留本来就会因前缀不符被拒）；`s=Download` 1 处
  （2 条变红）；TCP 形态 6 处（全部变红——其中「正文也参与改写」起初存活，因为正文行不叫 Via /
  Contact 本来就不会被改，等于「只扫头部」这条保护没有用例守住，补了「正文里一行长得像请求头
  也不动」的断言后死亡）；共享限流 5 处（全部变红，其中 3 处在真实 Redis 上）。
* 真实 ZLM 运行时脚本（当前二进制，全部通过）：`verify_cleanup_retry_runtime.py`——下载进行中
  `kill -9`，重启后恢复循环**启动时即**收尾（1 秒）：残留端口关掉、模拟器收到原下载对话内的
  BYE 且对话校验通过、日志行删除，对账没有参与，INVITE 带 `s=Download`；
  `verify_media_loss_runtime.py`（脚本按「下载也写日志」更新：断流 15.4 秒后一条合法 BYE，日志行
  随之删除）；`verify_playback_restart_runtime.py`；`verify_inbound_cancel_runtime.py`；相邻
  GBDevice 的 `smoke_local_tcp.py --skip-build`：`--media-loss` UDP / TCP-ACTIVE / TCP-PASSIVE、
  `--http-cancel`（TCP 信令下设备收到的请求头即 B60 的线上证据）。
* Rust 全量 `cargo test --no-fail-fast --locked`：**1320 通过 / 0 失败 / 33 忽略**（lib 1238）。
  真实库专项 **27 通过**：九个集成目标 21 条（PostgreSQL 16 / MySQL 8：JT1078 置离线 PG 5、MySQL 3，
  设备查询、平台通道、方言判据、日志存储往返与旧表升级 4），首次启动自动建表 4 条，序列同步 2 条；
  另有登录限流共享 1 条在真实 Redis（隔离的 15 号库）上通过。
* 隔离三方言 API 冒烟：SQLite / PostgreSQL / MySQL 各 **104 项通过 / 1 项预期失败**，三方言的失败项完全一致——`proxy/start` 对必然失败的 RTSP 地址回 500（本机这版 ZLM 回的是 `DESCRIBE:401 Unauthorized`，台账 E1 记的是 404，同一类：假地址本来就描述不了）。环境：临时 SQLite 库、一次性 PostgreSQL 库、一次性 MySQL 容器（空库由后端首启建表）、临时 ZLM、Redis 15 号库；用户自己的实例没有被碰。
* 全量 Playwright：**96 通过 / 0 失败 / 0 跳过**（4.3 分钟；一次性 PostgreSQL 库、Redis 14 号库、临时 ZLM（HTTP 18197、RTMP 11935、收流端口池 30550–30649、RTC 端口 18000）、后端 18201 托管 `web/dist`、SIP 模拟器）。含 WebRTC 真媒体（ICE connected、解出视频帧）、云录像、拉流代理、API Key，以及 `playbackRecovery.spec.ts` 新增的「录像下载」类型列断言。隔离环境里 RTC 端口不是 8000（被本机已有的 ZLM 占用），与目标部署拓扑的端口不同。
* 门禁：clippy 320 → **319**（新增 0——新代码里的 1 条当场修掉，`a44b9c5`）；`cargo fmt --all --
  --check` exit 0；`web/npm run build`（vue-tsc + vite）通过。release 模式下的测试本轮没有重跑
  （阶段四验过；本轮改动不涉及关闭溢出检查后会变的算术）。

**核实后不改的三项**（原因写进了台账）：B51——`/api/rtp/receive/open` 允许任意流名且不落库，
进程重启后分不清「漏掉的直播端口」与「等推流的手工端口」，把直播端口纳入对账前得先让手工开的
端口有持久化记录（对外行为变化，需要决定）；B46 的 TCP 信令对话重试——进程重启后连接没了，
只有设备重连并重新注册才有路可发 BYE，现有逻辑已是每 30 秒检查、设备一注册就重试、此前先关
端口，差的只是真机证据；完整路由集的重试——重建对话的 BYE 一直直接发往实际对端，生产代码不读
持久化的路由集，只在平台与设备之间隔着 SIP 代理时才有区别。

**仍未验证 / 未覆盖**：真机与 x99 部署；B59、B60 的真机验证（两者都改变设备收到的报文）；
多节点归属；重建的下载对话发 BYE 用的是重建时留出余量后的内存序号，不走日志里的序号预留
（那是回放 INFO / BYE 用的），重试时同一条 BYE 会重复同一个序号；兜底扫描对 `update_time`
解析不出的行同样判不了，仍需人工订正；没有重跑 release 模式测试。

2026-12-01：阶段四——遗留缺陷、代码债与文档（提交 `3996ac0`、`b3c91ac`、`da03851`、`880d159`、
`99ae420`、`5162124`、`20caefe`、`ccb08ac`、`d8502a4`、`333d2a3`、`a8a6efa`、`557b042`，
连同文档提交已于 2026-12-01 按用户要求推送到 `origin`）。

* **SIP 状态码（B49，`b3c91ac`）**：`StatusCode` 改成线路上的数字本身（登记的码有 associated const）。
  设备回 423、494 之类未登记的码不再被记成「Bad Request」；未登记的码按 1xx–6xx 类别给原因短语，
  未知的 1xx 也算 provisional。
* **入站 INVITE 的来电方闸门（B50，`99ae420`）**：设备（含对讲回呼）须在本进程有在线的登记地址，
  且 INVITE 的源 IP 与之一致（只比 IP，与 Keepalive 同一来源，B32）；登记过期不算；内存里没有时
  查库且须在线；配置过的上级平台不受此限，自称上级的不算。拒绝时回 403，不开端口、不建会话。
  开关 `[sip] require_registered_invite`，默认开。**它不是对 INVITE 的鉴权**：同网段仍可伪造源 IP，
  写进了代码说明与部署文档 1.9.2。
* **级联点播等待应答期间的 CANCEL（B52，`5162124`）**：等待 ZLM 分配发送端口的那段时间里，
  INVITE 登记为待应答的入站 INVITE，CANCEL 得到 200 加 487（沿用 180 的 To tag）；端口分配到手后
  收回，不登记对话、不排拉流。等待期间的重传只重发 180、不开第二个端口；应答后的 CANCEL 仍回 481。
* **B29 的三条 P3（`da03851`）**：`platform/channel/remove` 没移除任何通道时如实说；置终端离线不再
  覆盖 `update_time`（三个方言分支都改了）；`update_time` 解析不出时保持在线但打带手机号与原始值的
  告警。
* **单行 DELETE 回 404（`880d159`）**：设备删除、媒体节点删除、按 id 删行政区划、JT1078 终端通道删除
  （路径与查询串两个入口）、取消收藏的四个入口——目标不存在一律 HTTP 404 + code 404；批量删除仍回
  计数；通道删除的数据库错误不再回显给调用方。
* **回放恢复补测（B46，`20caefe`）**：11-08 计划的三条未勾用例补齐六个缺口（写日志后被杀、设备换地址、
  升级前的行、重试错误不泄密、同时重试、预留序号未发出）。顺带修掉两处：`restore_dialog` 绕过登记地址
  回退、直接读路由表，升级前写入的行被列为可重试却永远收不了尾；两次重试相互打架，第二次把一次成功
  的收尾报成「BYE 未发送，对话已保留供重试」——收尾现在按流排队并重读日志行。
* **代码债**：C10 全仓 rustfmt（`3996ac0`，此后每个提交 `--check` 为 0）；C1 把 SIP 收包路径的 20 项
  依赖收成 `PacketContext`（`a8a6efa`，五处签名不再逐个透传，clippy 少 11 条）；C2 逐条判定 37 个无
  生产引用的 `db::` 函数，删 35 个连同只测它们的用例（`333d2a3`，981 行，clippy 再少 7 条）。
* **文档与契约**：OpenAPI 受保护操作全部声明 401（`ccb08ac`，97 处 + 守门用例）；平台端点的
  `Json<T>` 提取器换成 `JsonOrEnvelope<T>`（`d8502a4`，实际 76 处，解析失败与 2 MB 上限都回
  `{code,msg,data}`，状态码不变）；`list-url` / `zip` 在 OpenAPI 里登记的响应类型与真实 JSON 对齐
  （`557b042`）——`list-url` 此前登记了并不存在的 `filePath` / `httpPath`。`filePath` 字段与取值按
  用户决定不变，文档写明它是 ZIP 在服务器文件系统上的绝对路径，取文件用 `url`。
* **B30**：release 模式下的测试执行已验（见下）；转换流水线 `scripts/dialect-migrate/` 登记退役。

证据（均为 **SIP 模拟器 + 真实 ZLMediaKit / 真实 PostgreSQL 16 / MySQL 8，不是真机验收**）：

* 变异验证 **45 处全部变红**：B49 6、B29 P3 4、DELETE 404 7、B50 7、B52 6、B46 补测 8、OpenAPI 401 1、
  `JsonOrEnvelope` 4、响应形状 2。B46 补测里有一处变异起初存活（应答后仍在会话管理器里留条目），
  补了一条断言后杀掉。C1 / C2 / C10 是重构与删除，以测试与真实路径验证，没有变异步骤。
* 真实 ZLM 运行时脚本：`verify_inbound_cancel_runtime.py` 6/6（含新增的「未登记来电方 403、不开端口」），
  C1 之后在新二进制上复跑仍 6/6；`verify_cascade_pull_runtime.py`（新）2/2——后端与 ZLM 之间放一个只拖慢
  `openRtpServer` 的代理，把 CANCEL 确定地落在等待窗口里。TCP 信令路径另用 `tcp_register_probe.py`
  在 C1 之后的新二进制上验过：经 TCP 注册得到 200，平台的 MESSAGE 回到同一条 TCP 连接。
* Rust 全量 `cargo test --no-fail-fast --locked` **1296 通过 / 0 失败 / 30 忽略**；release 模式
  `cargo test --release --no-fail-fast --locked` 同样 **1296 / 0 / 30**（12 分 19 秒）。真实库专项
  **25 通过**（PostgreSQL 16 / MySQL 8：八个集成目标 15 条、恢复日志存储 4 条、首次启动自动建表 4 条、
  序列同步 2 条），release 模式下逐个目标重跑同样 25 条。
* 隔离三方言 API 冒烟 **各 105 项通过 / 0 失败**（SQLite 临时库、PostgreSQL 一次性库、MySQL 一次性容器）。
* 全量 Playwright **96 通过 / 0 失败 / 0 跳过**（一次性 PostgreSQL 库、临时 ZLM、SIP 模拟器，含 WebRTC
  真媒体：ICE connected、解出视频帧）。
* 门禁：clippy 338 → **320**（新增 0；C2 少 7 条、C1 少 11 条）；`cargo fmt --all -- --check` exit 0；
  `web/npm run build`（vue-tsc + vite）通过。

**仍未验证 / 未覆盖**：真机与 x99 部署；B46 的 TCP 信令对话重试、多节点归属、录像下载不写恢复日志；
B51（对账只覆盖下载与回放的流名）；平台端点 `Query` / `Path` 的拒绝仍是裸文本（只有请求体换了信封）；
B50 的闸门挡不住同网段伪造源 IP；多实例下登录限流不共享；CORS 默认值未收紧。

2026-11-26：直播、回放、下载与级联的迟到回调与异常时序（阶段二，提交 `052e99e`、`496ebc3`、
`9c85d27`、`d554925`，另有一个只动测试的修正 `99034d8`）。

* **超时回调的会话身份**：`on_rtp_server_timeout` 改读真实报文（端口字段是 `local_port`），
会话记下 ZLM 分配的收流端口；回调端口与记录不同、或到达早于「开端口时刻 + 配置的 RTP 超时」
的，判为旧会话的回调。
* **回放与下载的媒体丢失**：超时与注销回调统一走节点校验、一次性认领、一条 BYE，不再按流名
直接发 BYE；下载以超时作为结束信号；停止请求撞上收尾时不再留下没有对话的待清理条目。
* **关流失败后的重试**：每个 ZLM 节点一个清理队列，15 秒后第一次重试、间隔逐次加倍到 5 分钟、
最多 1024 条；重试前核对条带锁、本机会话占用与端口。单节点模式每 60 秒对账，关闭连续两轮
无主的下载与回放端口。`/api/playback/recovery` 的响应增加 `mediaCleanup`，系统信息页展示。
clippy 另抓到下载路径里一次没有 `.await` 的端口收回（端口既没关也没进队列），已修并有对应用例。
* **CANCEL**：只对还在等应答、branch 一致的入站 INVITE 回 200 加 487（INVITE 的 CSeq、平台的
tag），被取消的 INVITE 自己收回端口；平台发出的对话、已应答的、对讲、未知对话一律 481。
487 与对讲、级联点播的 200 进事务缓存。SIP 状态码补 480 / 481。

证据（均为 **SIP 模拟器 + 真实 ZLMediaKit，不是真机验收**）：

* 变异验证 **122 处全部变红**：超时回调 14、媒体丢失 25、清理重试 48、CANCEL 35。变异验证促成了
  三处收紧：清理队列的对账补了一条用例；CANCEL 里两个已被后面判断覆盖的前置判断删除；
  重传的 CANCEL 在缓存条目失效后的后备分支补了用例。
* 相邻 GBDevice 的 `smoke_local_tcp.py --skip-build` 七种模式全部通过：`--media-loss`（UDP /
  TCP-ACTIVE / TCP-PASSIVE，停编码器后平台发 BYE、回收 RTP、可重播）、`--idle-cleanup`、
  `--http-cancel`（UDP、TCP-ACTIVE、TCP-PASSIVE）、`--on-demand-stale`、
  `--reconnect --observe-rtp-timeout`。
* `mock/tools/cascade-platform/verify_cascade_dialog_runtime.py` 五种模式：接受并 ACK、推送媒体
  （FLV 1024 字节）、486 拒绝、迟到的 200、HTTP 中断，收流端口均被收回。
* `verify_media_loss_runtime.py`：直播 / 回放 / 下载停流后 15–16 秒各发出一条合法 BYE，
  日志行删除，被打断的下载落成 MP4（SQLite 与空 PostgreSQL 各一遍）。
* `verify_cleanup_retry_runtime.py`：在 ZLM 前放一个拒绝关闭请求的代理——BYE 后端口进入
  `mediaCleanup`、代理恢复后后台重试关掉；等待重试期间同名流重建，重试不动新端口、不多发 BYE；
  下载中 `kill -9` 后端，设备继续推流，重启 60 秒后对账收回端口。
* `verify_inbound_cancel_runtime.py`（模拟器新增 `--rx-journal`、`--sip-command-dir`）：设备 INVITE
  平台、等应答时 CANCEL，得到 100、200、487 且不留端口；INVITE 重传只重发 487、CANCEL 重传只重复
  200；应答后的 CANCEL 只回 481，端口由随后的 BYE 收回；抄走平台自己那路点播的 Call-ID 与 branch 的
  CANCEL 只回 481，直播不受影响；未知对话只回 481。
* Rust 全量 `cargo test --no-fail-fast --locked` **1208 通过 / 0 失败 / 28 忽略**。
  真实库专项 **23 通过**（PostgreSQL 16 / MySQL 8：八个集成目标 17 条、首次启动自动建表 4 条、
  序列同步 2 条；同一台 MySQL 上另有一个已初始化的库）。隔离三方言 API 冒烟 **各 105 项通过 / 0 失败**。
  Chromium 回归 `playbackRecovery.spec.ts` + `operations.spec.ts` **7/7**（筛选运行，模拟 HTTP 响应）。
  前端构建通过。
* 门禁：clippy 340 → 339 条、新增 0；`cargo fmt --check` 的既有欠账 127 → 121 处，本轮新增 0。

**仍未验证 / 未覆盖**：真实设备与多节点；对账只覆盖下载与回放的流名（B51）；端口池约 100 个，
端口被复用且越过时间闸的回调仍无法区分；对讲与级联点播的 CANCEL 只有单元测试（级联点播在等待
应答期间不可取消，B52）；入站 INVITE 不要求设备已注册（B50，留待安全加固）；SIP 状态码里其余
未知码仍回退成 400（B49）。x99 未部署。

2026-11-30：补跑阶段三的 Playwright。3E 里列了「登录与 API Key 的 Playwright 用例」，11-29 收尾时
没有跑，汇报里也没写明。

* **登录**：`smoke.spec.ts` 21 条通过（3B 的登录限流、失败审计、按来源 IP 计数经浏览器走通）。
* **API Key 回归（B54，提交 `2cf5a06`）**：`apiKey.spec.ts` 4 条里 3 条失败——弹窗里的密钥是 64 位。
  3B 加固把落库改成 SHA-256 时，创建接口把**落库的哈希**回给了调用方；重置接口仍把**明文**写库，
  而认证按哈希查找。两条路径上管理员抄走的 Key 都认证不过，自 `91c0040` 起生效并已推送。
  现在创建与重置都回 32 位明文、存它的哈希；哈希收口到 `user_api_key::key_hash`（创建、重置、
  启动迁移、认证四处共用，迁移不再先 trim）。新增 handler 级往返用例两条与路由级一条
  （创建 → `X-API-Key` 200 → 重置 → 新 Key 200、旧 Key 401、匿名与错 Key 401）；变异 6 处全红。
* **mock 验证脚本（提交 `e31130e`）**：`69f0fad` 里对临时 ZLM 白名单的放宽写成 `0.0.0.0/0`，
  ZLM 不按 CIDR 解析这一项，API 一律回 -100（HTTP 200，只看状态码发现不了），脚本会卡在等
  ZLM 就绪；那次改动之后没有实跑。改为镜像自带配置的默认白名单，对不上预期行直接报错。
  `verify_media_loss_runtime.py` 实跑通过（直播 / 回放 / 下载停流后各一条合法 BYE，15–16 秒）。
* **全量 Playwright**：当前代码上 **96 通过 / 0 失败 / 0 跳过**（25 个 spec 文件）。环境：一次性
  PostgreSQL 16 库、Redis 14 号库、临时 ZLM（HTTP 18197、RTMP 11935、收流端口池 30350–30399、
  RTC 端口改到 18000）、后端托管 `web/dist`、SIP 模拟器（推 RTP、20 秒心跳、5 秒报警）。含
  WebRTC 真媒体（`ICE=connected frames=3`）、报警、云录像产出新 MP4、拉流代理、API Key。
  2026-10-25 的 81/81 之后第一次整体运行。隔离环境里 RTC 端口不是 8000（被本机已有的 ZLM
  占用），与目标部署拓扑的端口不同。
* 门禁：Rust 全量 `cargo test --no-fail-fast --locked` **1257 通过 / 0 失败 / 28 忽略**；clippy
  339 条持平、新增 0；`cargo fmt --check` 欠账 122 处、新增 0；隔离三方言 API 冒烟各 0 失败。
  前端无改动，未重新构建（e2e 用的 `web/dist` 构建于 11-29，晚于最后一次 `web/` 提交）。

**仍未验证 / 未覆盖**：与 11-29 相同（真机、x99 部署、B29 三条 P3、B49–B52）。另：阶段二的
真实 ZLM 验证脚本在 `e31130e` 之后只复跑了 `verify_media_loss_runtime.py` 一条，其余
（CANCEL、清理重试、回放重启等）没有逐一重跑。

2026-11-29：阶段三——记录在案未修的项（提交 `2eabf96`、`91c0040`、`3c5b552`、`69f0fad`，
另有 3C 续一笔：5 个先查后写端点以影响行数为准）。

* **B47 凭据与管理面（3A）**：compose 必填 `GBSERVER_ADMIN_PASSWORD`、`GBSERVER_ZLM_SECRET`、
  `GBSERVER_RPC_SECRET`（缺省拒绝启动，与 JWT 弱密钥同一先例）；启动时用 Argon2id 把 admin
  口令换成配置值；ZLM 仓库默认密钥的 API `allow_ip_range` 收紧为回环 + 172.16/12
  （**文件级**默认——实测 `setServerConfig` 对该键回 `changed:0`、`getServerConfig` 从不回显，
  运行期无法下发；部署文档写明改文件 + 重启）；`docker/zlm/config.template.ini` 模板化密钥。
  `docs/DEPLOYMENT_GUIDE.md` 1.9.1 给出 x99 的操作步骤（未操作 x99）。
* **安全加固（3B，保持契约）**：panic 回 JSON 信封而不是断连；`AppError::Db/Config` 不再把
  原始错误回给客户端（细节只进日志）；ZLM hook 全部事件走统一鉴权入口；登录失败仍回 200
  加错误码，但落审计并按「用户名 + 来源 IP」限流（10 次失败 / 5 分钟）；API Key 落库改为
  SHA-256，启动把存量明文行升级（LENGTH≠64 启发式），查询串仍收但告警；CORS 改可配置
  白名单（默认不收紧）；STRICT 模式下 `[rpc].secret` 留空拒绝启动；审计层序修正——auth
  先于 audit 应用，401 也落库（用例先实证了此前不落库）。
* **B29 P2/P3（3C）**：`subscribe_mobile_position` 不再吞 DB 错；8 个批量关联端点回
  `{"affected": n}`、全未命中 404；5 个先查后写端点（`record/plan/update`、
  `platform/delete`、`media_server/save`、`proxy/save`、`proxy/update`）以影响行数为准
  （统一走 `require_affected`）。红灯用例用 SQLite `RAISE(IGNORE)` 触发器确定性复现
  「预检查命中、写侧影响 0 行」，不靠竞态；`record/plan/update` 另用超出 i32 的截断 id。
* **JT1078 终端去重（3D）**：`terminal_add` 先查存在性（同号与 `0139` 变体都拒绝）；启动
  迁移合并重复手机号（保留配鉴权码、id 最小的行，通道迁移），随后建唯一索引
  `uk_jt_terminal_phone_number`；在线统计改按 `DISTINCT phone_number`。迁移失败不拦启动。
* **启动顺序修复（冒烟抓出，在 `69f0fad` 内）**：`migrate_hash_stored_keys` 与
  `apply_admin_password` 都要查库，此前排在建表之前——全新 SQLite 库上启动即崩。已移到
  `init_db_tables` 之后；全新库启动、口令生效、登录 200 复验过。

证据（均为**模拟验证 / 本机容器**，不是真机验收）：

* 变异验证 **27 处全部变红**：B47 十处；3C/3D 十二处（其中三处因「硬编码数恰好等于期望」
  改成 99 并补不命中 id 与库态断言）；3C 续五处（删各自守卫即变红）。3B 为红灯→绿灯加固
  用例（panic 信封、CORS 双向、401 落库轮询）。
* Rust 全量 `cargo test --no-fail-fast --locked` **1254 通过 / 0 失败 / 28 忽略**。
  真实库首次启动专项 4 条（PostgreSQL 16 / MySQL 8）在启动顺序修复后复跑通过；真实库集成
  17 条见 2026-11-26 条目（本轮未改其覆盖的 SQL）。隔离三方言 API 冒烟各 **105 项 / 0 失败**
  （SQLite 临时库、PostgreSQL 一次性库、MySQL 一次性容器）。
* 门禁：clippy 339 条持平、新增 0；`cargo fmt --check` 欠账 122 处（比对器口径），阶段三
  新增 0（其中 2 处为 device_stub.rs 同一物理改动的 hunk 边界差异）；前端构建通过。
* 冒烟期间另修复一处（在 3D 提交内）：全新 SQLite 库启动即崩（见上）。

**仍未验证 / 未覆盖**：真机与 x99 部署（B47 的凭据轮换步骤已写进部署文档，由用户执行）；
B53 已决策（2026-11-29）：分享 token 创建不要求登录，保持现状；B29 的三条 P3（`platform/channel/remove`
计数口径、`parse_update_time` 脏值永久在线、置离线覆盖 `update_time`）未改；登录限流为单
进程内存口径（多实例不共享）；CORS 默认值未收紧。

2026-11-25：全新 PostgreSQL / MySQL 空库的首次启动自动建表（B48，提交 `e7eec87`）。
此前后端在这两种空库上打印「初始化完成」后立即退出，库里只有 6 张表。现在启动时若 `gb_device`
或 `gb_log` 缺失，就按初始化脚本补齐：只重放 `CREATE TABLE / CREATE INDEX`，`COMMENT ON`
尽力而为并在列迁移后再写一遍，种子（管理员与其角色）只写进空表；`DROP`、`ALTER`、`SET`
不重放；语句出错会让启动失败，只有「对象已存在」视为正常。整套重放幂等、不删数据，初始化
中途失败的库下次启动会接着补齐。SQLite 的首启路径没有改动。证据：

* 后端二进制不导入脚本，直接在空库上启动：PostgreSQL 16.15 与 MySQL 8.4 均启动成功，管理员
  可登录，方言冒烟各 **105 项通过 / 0 失败**（隔离 ZLM、一次性库）。
* 自动初始化出的库与手工导入脚本再启动的库做结构导出比对（PostgreSQL `pg_dump --schema-only`
  含注释 1407 行；MySQL `mysqldump --no-data` 669 行），**完全一致**。
* 真实库用例 4 条（`cargo test --lib -- --ignored db::schema_init::tests::startup_`，测试自建
  空库、需要能建库的角色）：空库首启、半成品库续建，PostgreSQL / MySQL 各一条，全部通过。
* 内存 SQLite 上的重放规则与解析用例 15 条；变异验证单元层面 18 处、真实库层面 4 处，全部变红。
* Rust 全量 `cargo test --no-fail-fast --locked` **1133 通过 / 0 失败 / 28 忽略**；clippy 与上一个提交持平、新增 0；
  格式差异与 HEAD 一致（我的改动新增 0 处）。

**未验证**：x99 与目标部署未更新。被旧版本弄成半成品的库升级后重启即可补齐，这一点有真实库
用例，没有在部署现场验证过。

2026-11-24：回放跨重启恢复（B46，此前记为生产阻断）。每条回放在开收流端口和发 INVITE
之前写恢复日志（流、节点、SSRC；写失败即不起流），收到 200 OK 落库对话标识与实际
信令路由，会话终结时删行。单节点模式下，服务启动时及之后每 30 秒收尾本进程没有对应
会话的日志行：关闭收流端口并向媒体节点确认，按日志重建对话（Call-ID 与两个 tag 原样，
CSeq 取记录值加 64）发送一次 BYE，删除日志行并释放被隔离的 SSRC。多节点模式只列出，
由管理员确认归属后重试；TCP 对话等设备在本进程从同一地址重新注册。
`/api/common/channel/playback` 改走同一起流路径：等待媒体就绪、流标识唯一、可停止。
证据（均为 **SIP 模拟器 + 真实 ZLM，不是真机验收**）：
Rust 全量 `cargo test --no-fail-fast --locked` **1118 通过 / 0 失败 / 24 忽略**；
17 处变异 16 处变红，余下 1 处由另一条保护单独守住；
真实库专项 **19 通过**（PostgreSQL 16.15 / MySQL 8，含旧日志表升级不丢记录）；
隔离三方言 API 冒烟 **各 105 项通过 / 0 失败**；
`mock/tools/sip-device/verify_playback_restart_runtime.py` 在 SQLite 与 PostgreSQL 上各
通过一遍——回放中 `kill -9` 后端，重启后收流端口关闭、模拟器收到原对话内的合法 BYE
（非法 0 条）、恢复列表与日志清空、新回放可用；重启时媒体节点不可达则记录保留并显示
原因，节点恢复后自动收尾；
前端构建通过，Chromium 回归 `playbackRecovery.spec.ts` 4/4、`operations.spec.ts` 2/2
（模拟 HTTP 响应）。
门禁：clippy 343 → 340 条、新增 0；`cargo fmt --check` 在 HEAD 上本就不过（C10），
本轮新增 0 处。
**仍未验证**：真实设备、多节点；录像下载未纳入恢复日志。同轮发现全新 PostgreSQL /
MySQL 空库上后端启动即退出（B48，既有缺陷；次日已修，见上一条）。

2026-11-24：2022 目录监控点类型写入 `gb_device_channel.point_type`，缺少字段时保留旧值；设备通道页及通道 API 展示该值。SQLite、PostgreSQL 和 MySQL 验证了新库写入、更新及旧库迁移，三方言 API 冒烟使用隔离 ZLM 与返回 404 的临时 RTSP 源通过。本机 GBDevice 经 UDP/TCP 信令同步 17 通道并核对 API；一类监控点的安装时间、联系方式及录像保存天数已支持保存和展示，X99 未部署。

2026-11-15：使用 x99 部署镜像构建隔离 PostgreSQL 16 + Redis 7 + ZLM 环境，
完整 Playwright **93/93** 通过，WebRTC 实际连接并解码。SIP Mock 分别验证设备
控制成功、拒绝、无回执时的 `confirmed`、`rejected`、`unconfirmed`；486 回放
拒绝及无媒体超时后 RTP 被回收，后者收到有效 BYE。隔离 ZLM 停止后点播明确失败，
恢复后 FLV 点播/停止成功；Redis 停止和恢复时诊断状态正确；PostgreSQL 停止时
查询报错，恢复后设备记录数量保持不变。匿名、普通用户、管理员对六项管理接口的
权限检查分别返回 401、403、200。
级联模拟上级实测正常接收时 ACK、推 RTP、读取 1024 字节 FLV、上级 BYE 回收
RTP；486 拒绝及重复应答、超时后迟到的 200、HTTP 客户端断开后迟到的 200 均
验证了相应 ACK/BYE 与 RTP 清理。

同轮发现生产阻断：隔离后端在活动回放中被强制终止并重启后，恢复列表无该记录，
原 RTP 端口仍在；进一步实测旧、新 RTP 端口同时存在且复用相同 SSRC。当前 x99
部署还接受默认管理员口令，其 ZLM 管理接口可用仓库公开密钥从局域网读取配置。
详见 `OPEN_ISSUES.md` B46、B47；以上问题修复前不能认定为可直接生产使用。
（2026-11-24：其中回放跨重启一项已修，见本节首条；B47 未变。）

2026-11-14：使用 x99 已部署镜像启动独立 SQLite 后端、独立 ZLM 和 SIP Mock，
不共用部署实例的数据或媒体节点；Playwright 全量 **93/93** 通过，包含本轮新
MP4 录像、FLV 和 WebRTC（ICE connected、解码 3 帧）。另以 SIP Mock 实测回放
起流、读取 FLV、暂停、恢复、定位、倍速和停止，Mock 核对对话并收到四条 INFO
及 BYE；级联 Mock 完成 401 摘要挑战、注册与心跳；JT1078 TCP Mock 注册成功，
平台显示在线且有位置。Rust 全量 **1001 通过、20 忽略**；隔离真实 PostgreSQL
专项 **9/9**、MySQL 专项 **4/4** 通过，含各自回放日志并发序号预留。
页面中部分边界测试使用模拟 HTTP 响应；真实设备、JT1078 媒体及音频、
回放跨重启恢复和级联全部故障时序未因此得到验证。

2026-11-14：x99 重装后的 Ubuntu 26.04 x86_64 已在 `192.168.3.87` 部署本地
工作区的 2.0.0 Release 镜像，使用 PostgreSQL 16、Redis 7 和 host 网络 ZLM；
数据库与 Redis 端口只绑定宿主回环，JT1078 TCP/UDP 60000 已映射。Docker、
后端、PostgreSQL 和 Redis 健康，ZLM 在线，远程前端、健康接口、管理员登录和
版本接口通过。独立 SIP Mock 注册后，Chromium 在真实 ZLM 下完成新 MP4 录像、
播放和删除、FLV 读取、WebRTC ICE 连接及解码（5/5）；测试设备已删除。
真机仍未验证，回放跨重启恢复等未完成项不因此视为完成。

2026-11-14：回放恢复列表对持久化记录新增信令路由匹配状态，比较本进程有效注册
证明与历史对端地址、端口及传输方式；定向测试覆盖缺少证明、地址或传输方式不匹配，
以及匹配时仍禁止重试。Rust 全量测试 1001 通过、20 忽略。匹配不证明设备身份唯一或对话可恢复；跨重启恢复与真机验证
仍未完成。
同日管理员页面增加信令地址状态及其限制说明；使用模拟 HTTP 响应的 Chromium
回归 4/4 通过，前端生产构建通过。

2026-11-14：直播停止时后端分别返回 RTP 收流及媒体流清理请求状态，避免将请求失败
记录成已清理；`accepted` 仅表示 ZLM 接受请求，不证明资源此前存在。直播页在 BYE
发送失败时保留重试入口，直播页和通道播放弹窗对媒体清理未确认均明确提示。Rust 全量
测试 1000 通过、20 忽略；前端构建及模拟 HTTP 的浏览器回归 7/7 通过。隔离真实 ZLM + SIP Mock 实测有效 BYE、
两项清理请求被接受，且停止后覆盖缩略图重试窗口未重新起流。首次运行因测试脚本错误
依赖未输出的日志而超时，改用节点健康接口后通过；真机未验。

2026-11-08：按用户授权在 x99（Linux x86_64，192.168.3.87）从 `6b7c7be` 构建
release 镜像 `sha256:882ef4e475dcbeedb28ca0a569940f82b493b6e16364d51d1b50ff9ebb8feb9b`，
使用隔离 Compose、独立 SQLite 卷及 ZLM host 网络部署；现有服务未替换。本机 Chromium
跨主机连接 x99 和 SIP RTP Mock，完整 E2E 92/92 通过，包含新 MP4、FLV 和 WebRTC
（ICE connected，接收 5125 字节并解码 1 帧）。首次完整运行的登录用例把默认密码写死
且未验证响应，结果不可信；修正后正确口令通过、错误口令失败，并完整重跑通过。
测试后停止 Mock、轮换测试 SIP 密码并重建后端，健康和随机管理员口令登录复验通过；
测试库含模拟数据。真实 GB28181 设备仍未接入，生产拓扑与其他数据库未在 x99 验收。

2026-11-08：TCP 注册应答回归测试使用两条真实 TCP 连接模拟同地址条目替换，验证
旧代次应答被拒且新连接未收到旧数据，新代次应答则送达；定向测试通过，Rust 库测试
926 通过、2 忽略。此为连接管理器中的同地址替换模拟，真实设备重连仍待验收。

2026-11-08：隔离 SQLite 后端与 Vite 开发代理下重跑
`playbackSeekRange.spec.ts`，4/4 通过；结合下方生产同源部署全套结果，回放测试
的 API 前缀判定已分别覆盖 `/dev-api` 和 `/api`。这些用例使用模拟 HTTP 响应。

2026-11-08：Docker Desktop Linux/ARM64 的 release 后端容器、隔离 SQLite、独立
ZLM 和 RTP SIP Mock（含自动报警）下，完整 Chromium 套件 92/92 通过，包含新录像、
FLV、WebRTC 和代理页面；WebRTC ICE connected、解码 3 帧。首次运行 89 通过、3 失败，
原因是回放测试将开发前缀 `/dev-api` 写死，生产同源部署实际使用 `/api`；改为读取
`E2E_API_PREFIX` 后完整重跑通过。代理用例新增隔离 ZLM/RTMP 地址覆盖，避免触碰已有
节点。测试有模拟 HTTP 响应的场景，且不替代目标 Linux 主机和真机验收。

2026-11-08：修正 `scripts/dialect_smoke.py` 的验收判定：CSV 验证文本表头，
不可用的测试 RTSP 源仅在 ZLM 返回 DESCRIBE 404 时算预期结果，其他失败返回非零
退出码。定向测试 3/3 通过；隔离 SQLite、PostgreSQL 16、MySQL 8 与真实 ZLM
逐一冒烟均为 105 项 OK、0 项失败；另将 ZLM 地址设为不可达，验证脚本退出码为 1。
上述结果不替代目标 Linux 主机和真机验收。

2026-11-08：三数据库 API 冒烟补充连接独立真实 ZLM，SQLite、PostgreSQL 16、
MySQL 8 各为 103 项 OK、2 项 BAD，失败集合一致：脚本将 CSV 文本按 JSON 判错，
以及故意不存在的 RTSP 源返回 404。push/start、push/stop 和 media_server/check
本轮均通过；各实例顺序运行，临时数据库及 ZLM/MySQL 容器已清理。该轮脚本即使出现
BAD 仍返回退出码 0，结论以输出逐项核对；该判定已在后续修复，见上。

2026-11-08：在隔离 SQLite、PostgreSQL 16、MySQL 8 数据库上以同一当前后端二进制
分别运行 `scripts/dialect_smoke.py`；三者均为 100 项 OK、5 项 BAD，失败集合一致：
CSV 被脚本按 JSON 判错，以及 proxy/start、push/start、push/stop、media_server/check
因本轮有意把 ZLM 地址设为不可达而失败。该轮脚本对 BAD 项仍返回退出码 0，故以输出逐项
判定，不能仅凭退出码称全通过；本轮也未覆盖三库各自的实际媒体路径。临时数据库和
MySQL 容器已清理，目标 Linux 主机与真机仍待验收。

2026-11-08：Docker Desktop Linux/ARM64 的 release 后端容器、独立 ZLM 容器及
SIP RTP Mock 执行 cloudRecord、playUrls 和 webrtcMedia 的 Chromium 用例，5/5
通过；新 MP4 为 109266 字节，Range 播放及删除通过，FLV 可拉取，WebRTC ICE
connected、接收 14085 字节并解码 2 帧。首次运行 FLV 和 WebRTC 通过但录像未产出；
补上 Compose 规定的 `TZ=Asia/Shanghai` 并等待媒体节点健康检查后重跑通过，因同时
调整两项不能单独确定失败原因。测试使用隔离 SQLite 和临时容器并已清理；不是目标
Linux 主机 host 网络或真机验收。

2026-11-08：当前代码在 Docker Desktop Linux/ARM64 构建 release 镜像成功
（镜像 `sha256:b33a175ed4eb2db5d911bf656950ff29cf73328a61a542b76b7e30acdbdd9a6d`）；
隔离容器以临时 SQLite 库验证健康、管理员登录、静态首页及三个版本接口通过。
初次构建因 Docker 注入的代理在容器中指向不可用的 `127.0.0.1:7892` 而失败；
本次构建参数清空代理后通过。此验证不覆盖目标 Linux 主机 host 网络、真实设备或
容器部署下的媒体闭环，不能替代目标环境验收。

2026-11-08：当前代码的隔离 SQLite 后端实测 `/api/server/version`、
`/api/server/system/info` 与 `/api/openapi.json` 的版本均为 `2.0.0`。

2026-11-08，基线 `986f762`：`web/npm run build` 通过；隔离 SQLite 后端直接提供
生产构建页面，Chromium 的 smoke、dashboard、deviceControl、channelPlayStop 共
32/32 通过。设备控制与播放弹窗部分用例使用模拟 HTTP 响应，不能证明真实设备或
媒体播放。以初始化 SQL 创建隔离 PostgreSQL 16 库和临时 MySQL 8 容器，显式运行
`postgres_jt1078`、`postgres_device_lookup`、`postgres_platform_channel`、
`mysql_catalog_channel`、`mysql_platform_channel` 的 ignored 专项，9/9 通过；
临时库及容器已清理。这不等同于三方言完整 API 冒烟。首次尝试未初始化 MySQL 表，
因缺表失败；导入两套初始化 SQL 后重跑通过。`docker compose ps` 因当前环境未提供
`GBSERVER_JWT_SECRET` 和 `GBSERVER_SIP_ADVERTISE_IP` 无法解析配置；本轮未做目标
Linux Compose 或 GB28181 真机验收。真实 ZLM + Mock 的媒体/录像浏览器闭环随后复验，见下。

2026-11-08 补充：隔离 SQLite 后端、独立 ZLM 容器和可推 RTP 的 SIP Mock 执行
`cloudRecord.spec.ts`、`playUrls.spec.ts`、`webrtcMedia.spec.ts`，Chromium 5/5
通过；本轮新 MP4 记录大小 133700 字节，录像播放（含 Range）及删除通过，FLV
可拉取，WebRTC ICE connected、接收 6159 字节并解码 3 帧。临时容器、数据库及
录像随测试清理。首次端口池设置为 21 个端口，低于 ZLM 要求的 36 个导致起流失败，
扩大到 61 个后重跑通过。Linux 和 macOS 叠加 Compose 配置以临时占位环境变量执行
`docker compose config -q` 通过，仅验证配置解析；目标 Linux 部署及真机仍待验收。

2026-11-08：回放流标识和 SIP Call-ID 改用独立 UUID，避免同秒或同毫秒请求复用标识；前缀保持兼容。八线程分别生成 10000 个流标识和 Call-ID 无重复；隔离 SQLite + 真实 ZLM + SIP Mock 的单路回放、控制、定位和 BYE 通过。相同设备并发回放的 SSRC 与媒体链路仍需专项验证，真机未验。

同日补充：SSRC 分配器改为原子占位并跳过已占用及超出 RTP u32 范围的编号，容量耗尽时返回错误；级联 INVITE 发送失败时释放本次分配。回放 INVITE 已使用独立编号，并在会话终止或删除时释放，凭据可防止误释放已复用的编号。隔离 SQLite 后端、SIP Mock 和真实 ZLM 已验证同设备两路并发回放出流，停止一路后另一路流和对话仍在。SSRC 查询现返回活动直播 INVITE 的实际编号，不再创建无主分配，无活动直播时返回业务错误；两种接口入口已在 Mock/ZLM 环境验证。级联成功会话释放和回放任务取消清理仍未完善，真机待验证。

2026-11-08：录像回放滑块按片段起止时间计算长度，无法计算有效时长时禁用定位。Chromium 使用模拟 HTTP 响应验证跨午夜 120 秒、两小时和未知时长三种情况；前端生产构建通过，真机未验证。

同日补充：回放页面保存启动时的设备、通道和流标识；切换片段先停止旧会话，停止失败保留旧会话供重试。离开页面时清理活动回放，迟到的起流响应也按其会话标识停止，并避免重复停止和播放器异步加载复活。Chromium 使用模拟响应验证切换失败与重试、离开页面时已有及迟到会话清理，回放页面测试 4/4、前端生产构建通过；真机行为仍待验收。

2026-11-08：回放定位报文在发送前拒绝无法解析、负数、非有限数及分秒越界的值，避免静默变成 `npt=0`；日期时间按 SDP 同一解析规则相对会话起点计算偏移，并拒绝范围外定位。定向测试覆盖跨午夜和时区；隔离 SQLite + 真实 ZLM + SIP Mock 实测两组接口发出 30 秒和 45 秒定位，范围外被拒绝。真机执行未验证。

同日发现并修复 SQLite 设备注册容量检查的控制流：未达到上限时也曾无条件返回 SIP 503。隔离库 + SIP Mock 在修复前复现 503；修复后回放闭环注册成功，另以包含一条初始化设备、上限为 2 的库验证新设备注册成功、超限设备收到 503、已登记设备可重新注册。真机未验证。

2026-11-08：通道播放弹窗快速关闭并重新打开时，等待前次起流及清理完成后再发新请求，避免迟到响应与新起流交错。Chromium 使用模拟 HTTP 响应先复现两次起流重叠，修复后验证请求顺序为起流、停止、起流；`channelPlayStop.spec.ts` 4/4 与前端生产构建通过。真实设备和目标部署仍待验收。

同日补充：迟到起流的停止失败时，弹窗在组件存续期间记住待清理设备和通道；重开先重试停止，重试仍失败则不发新起流。Chromium 模拟两次停止失败、再次重开后停止成功并起流，整组弹窗测试 5/5、前端生产构建通过。页面卸载后的设备流清理及真机行为仍需验收。

同日进一步补充：活动流关闭失败后切换通道时，保留原流设备和通道，重开先重试停止原流，再启动新通道。Chromium 模拟停止失败、重试成功和跨通道切换，整组弹窗测试 6/6、前端生产构建通过；真机仍待验收。

| 项目 | 本轮结果 | 证据范围 |
| 第十一轮深度代码审查 | 聚焦**多方言运行期改造的爆炸半径**与**十轮以来几乎没被正面覆盖的协议层**（`sip/`、`jt1078/`、`zlm/`、`scheduler/`、`cascade/`），派两个只读侦察 Agent 并行覆盖非 DB 层。共 **13 条**发现，**已全部修完并逐条变异验证**（B32~B44）。已修的 7 条：**①P0 Keepalive 劫持** —— SIP MESSAGE **无鉴权**且设备号取自 XML 正文，修复前任何人都能改写**任意已注册设备**的信令地址，而该地址正是平台 **19 处出站信令**的目标（点播/回放/下载 INVITE、PTZ、目录、BYE）⇒ 设备被劫持 + 平台变成出站跳板；现在地址只由带摘要鉴权的 REGISTER 写入，Keepalive 另加**来源 IP 闸门**（只比 IP不比端口，容忍 NAT 换源端口）。**②P0 JT1078 缓冲无上限** —— 未认证 UDP 可把服务端内存撑爆（且 `last_heartbeat` 在解析前刷新，会话永不过期）；现封顶 256KB。**③P1 JT808 校验码** —— 原实现先转义再算 XOR，正文含**奇数个** `0x7E`/`0x7D` 时差 `0x01`，终端拒收；既有往返测试恰好用偶数个，把洞完整掩盖；现按 JT/T 808 §5.3 重排。**④P1 SIP TCP 分帧** —— 对整块缓冲做严格 UTF-8 解码，GB2312 正文里的一个字节就让整条连接永久卡死；现改为只在头部做文本化并加三道上限。**⑤P1 级联存活判定** —— 「keepalive 超时检测」判的其实是「距上次 REGISTER 多久」（`note_liveness` 生产调用点为 0），阈值 180s vs 刷新周期 1800s ⇒ **健康上级每 3~4 分钟被误判 Failed**；现拆出 `last_liveness` 并补上生产接线。**⑥P1 全局方言入口未收口** —— 14 处调用点手上有 pool 却读进程级全局 ⇒ 审计日志保留策略在 PG/MySQL 上 100% 失效；现删掉全部全局入口，方言改成**必填参数**由编译器强制。**⑧~⑬**（第二批全部修完）：**⑧P1 INVITE 重传去重**（RFC 3261 §17.2.1，Call-ID+Via+CSeq 判据，命中即原样重发同一份 200 OK，并回收被覆盖会话的收流端口、接上此前无调用点的会话清理）；**⑨P2 级联注册改用服务端授予的 Expires**；**⑩P2 级联端口不再 `as u16` 回绕**；**⑪P2 调度器「本次不录像」名不副实 + 通道并发 + 跳过补发**；**⑫P2 ZLM 流计数改用绝对值**（问不到则保持原值）；**⑬P2 `has_schema` 区分「查不到」与「确实没有」**。**⑦P2 缺包统计回绕** —— u16 回绕让缺失区间横跨整个序号空间（65533 条）灌进 hook 报文与 UDP 重传 | `cargo test --lib` **871 通过 / 0 失败**；**真实库专项 11 通过 / 0 失败**（PG 16 / MySQL 8 容器 + 隔离库，新增 `tests/postgres_dialect_judgment.rs` / `tests/mysql_dialect_judgment.rs`）；`cargo fmt --check` **exit 0**；`cargo clippy --all-targets --all-features` **exit 0**（0 error / 0 warning）；**每条修复都做了变异验证**（先让测试变红再还原；方言那条 PG 报 `42883 function datetime(unknown, unknown) does not exist`）。7 个工作包按包独立提交（`cb3129a`/`a34f223`/`3ec77a6`/`70939b5`/`0616826`/`e4f7377`/`14292cf`）。**未验证**：真机 GB28181 / JT1078 终端在新闸门下的行为（尤其 NAT 换源端口的容忍度）；B32 会让「从未 REGISTER 过」的设备的 Keepalive 一律被拒（有意取舍，未在真机侧确认是否有依赖该非常规流程的设备）；`cargo build --release` **exit 0**（本仓库零告警，仅第三方 crate 的 future-incompat 提示）；目标 Linux Compose 实跑未验 |
| M4 多方言运行期改造（**一次编译三库全支持**） | 数据库后端从「**编译期互斥的三个 cargo feature 三选一**」改为「**三个驱动同时编进同一个二进制，运行期按 `database.url` 的 scheme 选库**」—— 改造前每次换库都要重新编译，现在换库只改配置文件。**①选型否决 sqlx `Any` 驱动** —— 在**真实 pg 16 / mysql 8 / sqlite 三库**上实测，`Any` 的类型覆盖有**硬缺口**：PG `BOOLEAN` 报 `Any driver does not support the Postgres type PgTypeInfo(Bool)`、MySQL `TINYINT(1)` 连整个 TINYINT 都不支持（`Any driver does not support MySql type MySqlTypeInfo { type: Tiny, ... }`）、PG `REAL`(float4) 与 Any 的 Double 不兼容、SQLite 布尔列是 INTEGER 与 `Option<bool>` 不兼容 —— 失败发生在**类型映射层**（`AnyRow::map_from` 调 `AnyTypeInfo::try_from`），**自定义 `Decode` newtype 绕不过**（`AnyValueRef.kind` 是 `pub(crate)`，外部拿不到值）→ 改用**各方言原生 pool + 运行期枚举分发**（`enum Pool { Sqlite(..), Postgres(..), MySql(..) }`），bool 列解码语义**完全不变**（`Option<bool>` 一处未改，改为参数绑定 `.bind(true)`）。**②运行期方言抽象** —— 新增 `src/db/dialect.rs`：`Dialect` 枚举按 URL scheme 推断（`sqlite`/`file` → SQLite、`postgresql` → PG、`mysql`/`mariadb` → MySQL），裸路径 `data/gbserver.db` 不再被误判成「未知 scheme」；schema 初始化改为运行期 `schema_sql(dialect)` 选择（`src/lib.rs`）。**③四个分发宏**（`src/db/mod.rs`）—— `dispatch!`（宏体必须是 future、不能带 `.await`）、`dispatch_exec!`（映射成 `ExecResult{rows_affected,last_insert_id}`）、`dispatch_dialect!`（每方言一份 SQL，分支块内可 `.await`/`?`）、`dispatch_exec_dialect!`（宏自己 await）；SQL 文本统一 `?`，由 `pool.sql()` / `dialect_sql()` 在**运行期**改写成 pg 的 `$1..$n`；方言专属语法（`UNNEST` / `ON DUPLICATE KEY` / `RETURNING` / `::text[]`）一律走 `dispatch_dialect!` 各分支自带 SQL。**④修掉三类「编译能过、运行才炸」的静默错误**（都是三 feature 同开后暴露的）—— **a. `#[cfg(feature=...)]` 分支不再互斥**（**28 处 → 0**，全改运行期 `is_mysql()`/`is_postgres()`：否则三个方言分支会**同时执行**，PG 上 `ALTER TABLE … ADD COLUMN IF NOT EXISTS` 语法错、SQLite 上多插一行、同一条 UPDATE 跑三遍）；**b. `dispatch!` 宏体内裸 `?` 在 PG 上必炸**（pg 预编译协议只认 `$1`；且 `? IS NULL` 还得写 `$2::text`，否则 `could not determine data type of parameter`）—— **411 处 → 0**，验收用**仓库自带的 `src/dialect_guard.rs` 守门人测试**当 oracle（不是人工核对）；**c. 三方言占位符数量不同**（MySQL 的 `ON DUPLICATE KEY UPDATE` 要把被更新列**再绑一遍** = 24；PG/SQLite 的 `ON CONFLICT` 用 `excluded.<列>` = 13）而 bind 链被合并 → PG 报 **`Malformed communication packet`**（**不是** SQL 语法错，排查方向极易带偏）→ 这类函数按方言各写一支。**⑤转换工具链入库**（`scripts/dialect-migrate/`，33 个脚本 = 31 个 Python 转换/体检 + 2 个 shell 门禁/流水线）—— 主转换器 `cfg_runtime.py`（cfg 方言分支 → 运行期按 pool 分发，**不合并各方言 SQL 文本**）、`fix_raw_placeholders.py`、`audit_symbols.py`（**符号集合**比对；行数对比会漏判）、`guard.sh`（膨胀双阈值：>1.25× 警告 / >3.5× 失败）、`run.sh`；审计基线固定用改造前的 `43b178b` | **`cargo build`（default = sqlite+mysql+postgres 三驱动同编）通过**，仅剩第三方 crate 的 future-incompat 提示（redis 0.25.4 / sqlx-postgres 0.7.4），**本仓库零告警**；`cargo test --no-fail-fast` **902 通过 / 0 失败 / 14 忽略**（837 lib + 65 集成；14 忽略 = 9 条 pg/mysql 真实库专项用例需 `TEST_POSTGRES_URL`/`TEST_MYSQL_URL` + 5 条 doc-test）；`cargo fmt --check` **0 违规**（⚠️ **上一提交 `9c7018f` 里写的「`cargo fmt` 干净」是错的，已更正**：当时实测 `cargo fmt --check` 报 **2 处 diff** —— 转换器把三个方言分支合并成**一条超长单行 `.bind(...)` 链**，超出 rustfmt 行宽；根因是转换流水线的最后一步只**打印**了「接下来：cargo fmt」而**没有执行**，所以流水线每次都会交出带格式违规的树。已由 `eda04f6` 修掉这 2 处（纯格式，逻辑零变化），并把 `cargo fmt --check` 变成流水线的**第 7 步门禁**（不合规即 exit 1）。此前 `4ffb5ea` 提交正文里那句「`cargo fmt`：干净」同样不可复现，一并作废）；`cargo clippy --all-targets --all-features` **0 error**；**符号体检零丢失**（基线 `43b178b`，169 个文件；仅 `DDL` / `SCHEMA_SQL` 两处常量**有意**改为运行期选择）；**膨胀守卫通过**（无异常膨胀）；**三方言真实库冒烟**（`scripts/dialect_smoke_all.sh` —— **一个二进制起三个实例，只改 `GBSERVER__DATABASE__URL`**）：sqlite **100 OK / 5 BAD**、postgres **102 OK / 5 BAD**、mysql **102 OK / 5 BAD**，**三方言失败项集合完全一致**（CSV 导出非 JSON + `proxy/start` + `push/start` + `push/stop` + `media_server/check`，**全是环境原因**：媒体节点仍记着旧 LAN IP `192.168.3.88`，本机已变 `192.168.3.149`（见 E6）→ 三个方言**同样**连不上 ZLM）；pg/mysql 比 sqlite 多 2 条 `alarm/handle`/`alarm/detail` 是**数据差异**（pg/mysql 库里已有告警行，sqlite 库没有）而非行为差异。**未验证**：pg/mysql 的 9 条 `#[ignore]` 真实库专项用例本轮**未跑**（`cargo test` 里是「跳过」，不能算已验证）；`cargo build --release` 本轮**未复跑**；真机 GB28181 / JT1078 终端在多方言二进制下的表现**未验**；目标部署环境（Linux Compose）的三方言实跑**未验**；转换流水线 `run.sh` 从基线**整条重跑**的可复现性本轮**未验**（本轮是增量改的） |
| M4 多方言运行期改造的**连锁修复**（判据用错 + CI / 容器构建失效） | 上一行那轮改造把编译期方言分支改成了运行期，但**判据选错了对象**、且**下游的可执行步骤没跟着改**，本轮查出来并修掉。**①判据用错（505 处）** —— 改造前方言分支是 `#[cfg(feature = "postgres")]`（**编译期**决定，对某个构建永远正确），改成运行期后部分站点被写成 `crate::db::dialect::current()`（**进程级全局**，只在「一个进程一个库」时与 pool 的方言一致）。测试里直接构造 `Pool::Postgres(..)` 时全局仍是默认 sqlite → 走错分支 → **两个真实 PG 缺陷被实测抓到**：**a. `get_device_by_device_id` 的 `channel_count`** —— 少了 PG 专有的 `::INTEGER`，PG 的 `COUNT(*)` 是 int8 而 Rust 侧按 `Option<i32>` 解 → `mismatched types; Rust type Option<i32> (as SQL type INT4) is not compatible with SQL type INT8`；**b. `batch_insert_channels`** —— SQL 走了全局的占位符改写，`?` 没被改成 `$1` → PG 报 `syntax error at end of input`。修法：全仓 **505 处**判据统一改成 **pool 自己的类型**（`pool.dialect()` / `pool.sql(...)`），转换器 `scripts/dialect-migrate/fix_pool_dialect.py`（新）+ **编译器当 oracle**（定点修 pool 变量名）；**真正需要全局的两类**（`#[cfg(test)]` 里「该造哪个方言的 mock pool」、明确的 SQLite 测试用字面量）保留并注明理由。**②新增第二条守门人** —— `src/dialect_guard.rs` 增加 `dialect_branch_must_use_pool_dialect_not_process_global`：扫出**非测试代码**里用进程级全局选方言分支的地方；**变异验证**过（故意注入 1 处 → 精确报出 `src/db/role.rs:80` 并变红 → 还原后恢复绿）。**③CI 与容器构建都曾经是坏的** —— 这轮改造让 `--no-default-features --features <单个方言>` **必然编译失败**（`src/db/mod.rs` 的 `compile_error!`），而 CI 的 `feature-matrix` 三条 leg、`justfile` 的 6 个 recipe、**Dockerfile 的 `GBSERVER_DB_FEATURE` 建参**全都用的这条命令 → 每次推送 CI 全红、镜像构建必失败。已按新模型重写：CI 的 `feature-matrix` 换成 `dialect` job（三驱动同编 + `dialect_guard` 守门人 + **PostgreSQL / MySQL service container 上的真实库专项用例**）；`justfile` 的 `pg`/`mysql` 改成「改 database.url 不改编译」，`feature-check` 改成 `dialect-check`；Dockerfile 去掉方言建参（**一个镜像服务三种方言**），两个 compose 同步去掉 build args。**④各处文档与注释的旧模型说法** —— `CLAUDE.md` / `AGENTS.md` / `database/README.md` / `config/application.toml` / `Cargo.toml` / `scripts/dialect_smoke.py` / `mock/TEST_PLAN.md` / `mock/scripts/run-all-tests.sh` / `docs/DB_DIALECT_NOTES.md` / `docs/DEPLOYMENT_GUIDE.md` 里「按方言分别编译」的旧说法与命令全部改掉（其中 `mock/scripts/run-all-tests.sh` 与 Dockerfile 是**可执行**的，照旧会失败） | `cargo fmt --check` **exit 0**；`cargo check --all-targets` **exit 0**；`cargo test --no-fail-fast` **903 通过 / 0 失败 / 14 忽略**（+1 是新增守门人）；`cargo clippy --all-targets --all-features` **exit 0 / 0 error**（358 warning 为仓库既有风格告警）；**9 条 `#[ignore]` 真实库专项用例在真实 PostgreSQL 16 / MySQL 8 上 9/9 通过**（改造前 2 条 PG 失败 → 现全绿，**B30 ① 关闭**）；符号体检相对基线 `43b178b` 仍零丢失；膨胀守卫通过；**三方言真实库冒烟三方言失败项集合完全一致**（各 5 项，全是 ZLM 不可达 + CSV 非 JSON 的环境原因）。**未验证**：新的 CI `dialect` job（GitHub Actions 上的 service container 与客户端可用性）**未在 GitHub 上实跑过**（CI 是 `workflow_dispatch` 手动触发），其**底层命令**已在本地真实库上验证通过；改后的 Dockerfile **未实跑** `docker build`；`cargo build --release` 本轮未复跑；真机 GB28181 / JT1078 终端在多方言二进制下的表现**未验**；目标部署环境（Linux Compose）三方言实跑**未验** |
| M4 代码审查轮九（PostgreSQL 方言回归 + 写端点假成功 + 号码 BCD + 日志保留与安全） | 本轮由**三条独立线索**指向同一处（`db/jt1078.rs` 的 `mark_terminal_offline_if_stale`），最后由**两路独立 verifier** + 自查在**真实 PostgreSQL** 上坐实。**①P0 第七轮引入的 PostgreSQL 方言回归** —— 第七轮把原本**单条原子条件写**改成「SELECT 判定 → 再按 id UPDATE」时丢了方言分支，留下**两个各自独立**的 PG-only 失败点：**裸 `?` 占位符**（pg 的预编译协议只认 `$1` → `syntax error at end of input`）与 **`id` 解码成 `i64` 而列是 INT4**（pg 的 `gb_jt_terminal.id` 是 `serial` → integer(4)，sqlx-postgres 类型检查严格 → `mismatched types; Rust type i64 (as SQL type INT8) is not compatible with SQL type INT4`）。**只修占位符仍失败** —— 实测两步分别触发（改回裸 `?` → syntax error；只把 i32 改回 i64 → INT8 vs INT4）。错误被 `cleanup_once` 吞成一条 warn → **无声失败**：终端永远显示在线、平台照样给它下发命令，而它其实从未重新鉴权过；而 `config/application.toml` 明写 PostgreSQL 是「生产主力」库 → 占位符改走 `dialect_sql`、`id` 改解 `i32`（与 `JtTerminal.id` 一致，三方言都通）。**②P2 第七轮把原子条件写退化成先查后写 → TOCTOU**（心跳在读与写之间到达 → **活着的终端被写回离线**；心跳路径确实会刷新 `update_time`）→ `UPDATE … WHERE id = ? AND update_time = ?`（带上**读到的原值**，心跳改了就条件不成立）。**③P2 方言占位符没有统一出口**（2026-09-12 的 pg 冒烟抓到 23 处同类，修完无防复发机制，第七轮又新引入 1 处）→ 新增 `src/dialect_guard.rs`：扫描 `src/` 找出**在 pg 构建下会被编译**却仍用裸 `?` 的语句（cfg 分段 + 字面量归属的静态分析，非正则），必须被 `dialect_sql` 包裹或在 mysql/sqlite 分支里。**④P1 写端点「目标不存在仍回 200」的假成功还有 7 处**（第八轮只修了 API Key 那 4 个；本轮把全仓 **242 个写端点**逐个核过）—— `common/channel/update`、`common/channel/reset`、`region/update`、`group/update`、`platform/update`、`platform/channel/custom/update`、`push/update`（后者写的是 `Ok(_)`，**像「已 match 检查过」实际什么也没比对**）→ 统一走 `handlers/mod.rs::require_affected` 一个出口，命中 0 行 → **404**（与仓库既有约定一致）；`platform/channel/custom/update` **不能**用返回值判存在性（`db/platform_channel::update` 在两个字段都为空时提前 `return Ok(0)`）→ 改为先按 id 查存在性。**⑤P1 JT1078 终端手机号的 BCD 填充方向与国标相反** —— 编码是**右补零**、解码是 `trim_end_matches('0')`，两者**不互为逆运算**：真实号码以 0 结尾时被**截断一位**（平台用它当终端身份，管理员按真实号码查不到）、不同号码**塌缩到同一个 `terminal_addrs` key**（→ **A 车的指令发给 B 车**）、对**按国标发报的真实终端**更糟（标准是左补零 → 解出来带前导 0 → 与管理员填的号码**对不上**）。国标依据（多个独立来源一致，JT/T 808-2013 §5.4.1.2）：「手机号不足 12 位，则**在前**补充数字，大陆手机号补充数字 0」→ 编码改**左补零**、解码改**去前导 0**，两者成为严格逆运算；仓库自带的 JT1078 模拟器同步改；另加 `canonical_phone` 统一管理员手填与设备上报的形态。**⑥P1 日志保留策略是死配置** —— `audit.retention_days`（90）**除定义处零命中**、`db::log::delete_before` **没有生产调用点**、`db/audit_log.rs` **连删除函数都没有** → 两张表**无限增长**（实测 e2e 共享库：审计 **19 万行** + 系统日志 **6.8 万行**，库文件 **49MB**）→ 新增两个删除函数 + 后台定时任务（`[log]` 段配置）；**截止时间必须在正确的时钟里算**：`gb_audit_log.create_time` 由**数据库**写（sqlite 是 UTC、mysql/pg 是会话时区）→ 由 `dyn_where::days_ago_expr` **在数据库自己的时钟里**算；`gb_log.time` 由**平台自己**写（`Local::now()`）→ 在 Rust 里用同一时钟同一格式算。**⑦P1 安全** —— 弱密钥校验失败的信息**回显了密钥值**（→ 进 `gb_log` → **普通用户导出日志即拿到签名密钥 → 伪造管理员 token**），且 `/api/log/list` 与 `/api/log/file/*` **结构上就没有 HeaderMap**（任何登录用户都能导 5 万行）→ 弱密钥表改成 `(密钥, 说明)` 只说说明不回显值；两个日志端点补 `HeaderMap` 并走 `require_admin`。**⑧P0 容器化部署用的是仓库里公开的 JWT 密钥且启动只告警**（HS256 对称签名，**密钥即身份**）→ `docker-compose*.yml` 的 `GBSERVER_JWT_SECRET` 改成**必填**（`${…:?…}`，没设就拒绝启动）并默认开 `GBSERVER__SECURITY__STRICT: "1"`（弱密钥 → 启动即失败）；本地 `cargo run` 不受影响。**⑨P2 冒烟脚本建了 `smoke-user-*` 用户与同名角色却从不清理**（共享库已堆 9 个）→ 脚本记下 id、末尾先删用户再删角色，并**逐条校验结果** | `cargo fmt --check` 通过；全量 `cargo test --no-fail-fast` **896 通过 / 0 失败 / 3 忽略**（lib 831 / 集成 65），并用 `--list` **独立核对**清单条数（831 + 65 = 896，吻合 → 没有「cargo 判定 fresh 而产物不是当前源码」的陷阱）；新增 `tests/postgres_jt1078.rs`（`#![cfg(feature = "postgres")]` + `#[ignore]`，需 `TEST_POSTGRES_URL` 指向隔离库）**4 条用例在真实 PostgreSQL 上 4/4 通过**；新增 `src/dialect_guard.rs` 守卫 1 条；三方言构建**零告警**（pg / mysql / sqlite 各一遍），`scripts/dialect_smoke.py` 三方言都只剩 **2 项「预期失败」**（CSV 导出非 JSON、proxy/start 指向不存在的 RTSP 源）；前端 `npm run build`（vue-tsc）通过；全量 Playwright **81 通过 / 0 失败（4.6m，含真实 WebRTC：ICE=`connected`、解出 3 帧）**；新增 `router::tests::write_endpoints_on_missing_row_return_404` 1 条（7 处写端点「目标不存在必须回 404」的回归守护；断言**收集全部结果再统一报错**，而不是逐条 `assert_eq!` —— 后者回归时只在第一个坏掉的端点上 panic，看不出其余 6 个是修好了还是同样坏了）；**变异双向验证 5 组**：① 把 `SELECT` 改回第七轮原样（裸 `?` + `i64`）→ pg 上 **4 条全红**（syntax error at end of input）；② 只把 `i32` 改回 `i64`（占位符已修）→ **4 条全红**（INT8 vs INT4）；③ 去掉 `dialect_sql` → 守卫**变红并精确指出行号**；④ 去掉 `require_affected` 的 404 检查 → 写端点用例里**走统一出口的 5 处全红**；⑤ 去掉 `platform/channel/custom/update` 的存在性查询、并把 `push/update` 的 `Ok(0) => Err(404)` 改回 `Ok(_)` → **另 2 处变红**（④⑤ 合起来正好覆盖全部 7 个端点）。**e2e 首跑 76/5 的教训**：那 5 条媒体用例失败**不是代码回归** —— 重启 SIP 模拟器时漏了 `--auto-bye-secs 0`（默认 3 秒 = 设备端收到 INVITE 就主动 BYE，提前拆掉播放会话），设备端 BYE 之后平台 `/api/play/stop` 自然找不到 invite session；补上该参数后单跑 8/8 通过、全量复跑 81/81 —— **「测试失败」先分清是代码回归还是环境配置**，否则会把环境问题当回归去「修」代码。**三方言构建门禁当场抓到 1 个真缺陷**：MySQL 专属分支把 `dialect_sql` 的 `Cow` 按值传给 `sqlx::query`（sqlite/pg 分支不编译那段，只有 MySQL 炸）→ 已修。**未验证**：MySQL 侧 `rows_affected` 的 `CLIENT_FOUND_ROWS` 路径未经真实 sqlx 连接端到端验证；真机 JT1078 终端；`phone_number` 历史去重与唯一约束；本地墙钟历史行的数据订正（需知道部署时区） |
| M4 代码审查轮八（API Key 台账排序 + 写操作静默成功 + 分页偏移溢出） | 起点是第七轮残留的 e2e 失败（`apiKey.spec.ts` 的「创建后可鉴权调用…」与「选了未来的过期时间后…」查不到自己刚建的那行），查下来是**四个独立缺陷**叠在一起。**①P1 API Key 列表按 `id` 升序 → 新建的 Key 落在最后一页** —— `db/user_api_key.rs` 的 `list_paged`（三方言分支）与 `list_by_user_id` 都是 `ORDER BY id`（升序），前端每页 20 条；库里一旦超过 20 条（共享 e2e 库实测 **23** 条，含 `e2e-partner`/`curltest`/`proxytest` 等历史遗留），**新建的 Key（`id` 最大）就落到第二页** → 管理员建完 Key 回到列表页根本看不到自己刚建的那条。这是产品缺陷不是「数据脏」：凭证台账页的主要用途就是「刚建的那条要能立刻找到、立刻停用或删掉」；仓库其它列表（设备、审计日志、系统日志、JT1078 终端、录像）一律「新的在前」，API Key 列表是异类 → 三方言分支与 `list_by_user_id` 全改 `ORDER BY id DESC`；前端建完 Key 再把页码重置回第 1 页（否则停在第 3 页刷新，新 Key 仍在别的页里，「刚建完却看不到」等于没建）。**②P1 e2e 的 `cleanupLeftovers` 不传 `id` → 「清理」一直是空操作** —— 删除端点是 `DELETE /api/userApiKey/delete?id=`（`IdQuery.id`），而该 helper 只把列表 URL 换成删除 URL、**没带 `id`** → 后端一律回 400「缺少 id」，**一行都没删掉**，于是 ① 的现象被放大 → 删除时带上 `?id=`、翻页清到空为止，并**逐条校验结果**（`!res.ok` 或 `body.code !== 0` 就抛错），让「清理失效」当场失败，而不是留下脏数据、等后面某条断言以另一种面貌炸掉。**③P2 API Key 的写操作在目标不存在时静默「成功」** —— `remark`/`enable`/`disable`/`reset` 都忽略 `UPDATE` 的 `rows_affected`；`reset` 最有害：目标不存在时照样回 200 + 一个**从未被存储**的密钥 → 前端弹「请立即复制密钥」、管理员抄走 → 用起来必然 401，而界面全程显示「成功」→ 按仓库既有约定（`jt1078` 终端删除、`platform` 目录删除都是「影响 0 行 → 404」）回 **404**，并补 4 个端点的 OpenAPI 404 声明；三方言 `rows_affected` 语义一致（MySQL 侧 sqlx 握手开了 `CLIENT_FOUND_ROWS`，回的是**匹配**行数而非**改变**行数，否则「启用一个已启用的 Key」会被误判成 404）；**`delete` 不动**（DELETE 幂等是仓库写下的契约，`router::tests::authenticated_collect_roundtrip_updates_business_storage` 断言重复删除回 `code:0`）。**④P2 分页偏移的 `u32` 乘法溢出** —— `(page.saturating_sub(1)) * count` 里 `page`/`count` 都是 `u32`，而 `page` 直接来自查询串、没有上限；`page=4294967295`、`count=100` 时 `4294967294 × 100 = 429496729400` **超出 `u32` 上限** → debug 构建直接 panic（`attempt to multiply with overflow`，handler 链路上**没有 `CatchPanic` 层**，panic 会打断整条 HTTP 连接），release 构建则**回绕**成 `4294967096`（请求第 N 页却拿到别的页）；同类写法共 **29 处**（`db/` 21 处 + `handlers/` 8 处），覆盖平台、通道、推流、代理、录像计划、日志、审计、用户、API Key、JT1078 终端、公共通道、设备、设备通道、报警、移动位置、SY 相机等几乎所有列表端点 → 新增 `src/pagination.rs` 统一用 `i64`/`usize` 算偏移（`offset`/`offset_usize`/`offset_i64`），29 处全部改用；其中 4 处 `page`/`count` 本来就是 `i64` 的旧写法在 `page = 0` 时会算出**负的 OFFSET**（PG/MySQL 直接报错、SQLite 当成 0，三方言行为不一致），`offset_i64` 把 `page < 1` 一律按第 1 页算；顺带修掉一个**步长与页长不一致**的隐患（`device`/`jt1078`/`platform`/`platform_channel`/`stream_proxy` 的 `LIMIT` 用 clamp 后的值、`OFFSET` 用 clamp 前的 `count`，`count` 超上限时翻页会跳过整段数据；当前所有调用方都先 clamp 到同一上限，尚未触发） | 新增 `src/pagination.rs` 单测 4 条 + `src/db/user_api_key.rs` 的 `ordering_tests` 4 条（新 Key 必须落在第一页第一行、倒序翻页不重不漏、`list_by_user_id` 同口径、超大 `page` 不 panic）+ `src/router.rs` 的 `api_key_write_on_missing_row_returns_404` 1 条（四个写端点目标不存在时必须回 404，且**不得回出密钥**）。**变异双向验证 5 组**（逐组确认「改回旧实现 → 变红 → 改回 → 变绿」）：①`list_paged` 改回 `ORDER BY id` → 2 条红；②`list_by_user_id` 改回 `ORDER BY id` → 1 条红；③偏移改回 `(page.saturating_sub(1)) * count` → 超大页码那条红（panic）；④`pagination` helper 改回旧 `u32` 算法 → 2 条红；⑤去掉 `require_api_key_affected` 的 404 检查 → 404 那条红（回 `code:0`）。`cargo fmt --check` 通过；全量 `cargo test --no-fail-fast` **891 通过 / 0 失败**（lib 826 / 集成 65；并用 `--list` 独立核对清单条数 = 826，确认 9 条新用例真的编进去了，避开「陈旧二进制」陷阱）；三方言构建**零告警**；`scripts/dialect_smoke.py` 三方言都只剩 2 项「预期失败」（CSV 导出非 JSON、proxy/start 指向不存在的 RTSP 源）；前端 `npm run build`（vue-tsc 类型检查）通过；全量 Playwright **81 通过 / 0 失败（4.5m；此前失败的「创建后可鉴权调用…」与「选了未来的过期时间后…」两条现已通过）** |
| M4 代码审查轮七（第四轮复核结论 + 据此修复） | B21 遗留的「JT1078 锁序与条件写的独立复核」由**一路**独立 verifier 完成（写了 CPU 预算：单代理、限并行、只跑定向测试，复用仓库 target 不新建），结论 **PASS** —— 条件写确实有效、锁序无环、合并作用域确实关闭复活窗口、被删的空操作确为空操作。但它同时指出 **2 个 P2 + 5 个 P3**，本轮已修其中 5 处：**①P2 条件写逐行判定 → 重复 `phone_number` 造成"半离线"**（`phone_number` 无唯一约束，同一 phone 可能多行；原来 `WHERE phone_number=? AND update_time<?` 逐行求值 → 旧行被置离线、新行仍在线，在线统计仍把死终端算在线）→ 现取**全部**行、逐行解析、**全部都过期才置离线**，并按 **id** 精确写；**②P3 历史遗留的 `update_time` 格式让条件写恒成立**（该列历史上写过**三种**形状：当前是 UTC 墙钟纯格式、旧版 `update_auth_code`/`update_last_position` 写 **RFC3339**、还有一段用 `chrono::Local::now()`；用 SQL 比字符串时 RFC3339 的第 10 位 `'T'`(0x54) 恒大于纯格式的 `' '`(0x20) → 同日内的历史行**恒被判成"比 deadline 新"** → 那些终端**永远显示在线**）→ 改在 **Rust 里**解析成 epoch 再比（兼容纯格式/RFC3339/带毫秒纯格式）；**遗留**：与纯格式**同形不同基准**的"本地时间"那批无法从字符串区分，需一次性数据订正；**③P3 `terms.retain` 的 O(T×R) 扫描在 sessions 锁内**（实测 1 万终端 + 同时掉线 1000 台 → 锁内约 **8ms**，10 万条约 **56ms**，期间**所有**入站 JT1078 报文都要等）→ `removed` 改 `HashSet` → O(T+R)；**④P3 注释"宁可晚一个清理周期再置离线"不实**（会话摘掉后该 phone 已不在 `terminal_addrs` → 下一轮不会再看到它 → 条件不成立就是**一直不置离线**）→ 注释改准；**⑤P3 源码契约测试有残余缺口**（原判"取锁行在作用域内"，`drop(map)` 提前释放锁就抓不住）→ 改判 `terms.retain(` **调用行**，并双向变异验证。**另补**：原先的夹具把 `update_time` 回拨 2 分钟绕开同秒，生产超时是 60s、真实形态没被覆盖 → 补了按生产量级的用例 | 新增 **7 条**离线标记专项测试（正常超时/刚活跃/历史 RFC3339 过期/历史 RFC3339 刚活跃/重复行半离线/重复行全过期/解析器三种形状）并做**变异双向验证**（去掉 RFC3339 解析支 → 2 条变红；恢复 → 变绿）。全量 `cargo test --no-fail-fast` **882 通过 / 0 失败**（lib 817 / 集成 65）；三方言构建**零告警**；`scripts/dialect_smoke.py` 三方言都只剩 2 项"预期失败"；全量 Playwright 81/81。**独立复核未能覆盖**（记在案）：pg/mysql 方言下条件写的实机行为（本轮只跑 SQLite；SQL 三方言同构，但 pg/mysql 的 collation 对定宽 ASCII 时间戳的排序只有推理、无实机证据，schema 里 `update_time` 是 `varchar(50)` 且**未指定 collation**）、真机 JT1078 终端、多实例共享 DB 与机器时钟不一致的情形 |
| M4 代码审查轮六（SY 第三方契约面专项） | 前五轮审的是「最近几轮改动引入的缺陷」；本轮换角度 —— 把 `/api/sy/*` 当成**对外 API** 审：对 24 个 SY 端点做**运行时**审计（真实 HTTP 请求，逐条看响应形状）+ OpenAPI 描述逐条核对，查出 3 个问题。**①P1 非法查询串回的是 axum 裸文本、不是契约信封** —— `Query` 提取器拒绝会**绕过 handler** 直接回 `text/plain` 的 400/415/422，handler 里怎么写都救不回来；SY 是第三方对接面，对接方按 `{code,msg,data}` 解析，裸文本会**直接让它的解析器炸**。实测修复前 `GET /api/sy/camera/list?online=1` → **HTTP 422 + text/plain**。现新增 `error::envelope_rejection_errors` 中间件挂在 SY 子树上，把「纯文本的 400/415/422」包回信封（`code` 取 HTTP 状态码），其它响应一律放行。**②P2 SY 相机列表的布尔参数违反仓库自己的约定** —— `online`/`traditional` 用 serde 原生 `Option<bool>`，查询串里**只认 `"true"`/`"false"`**，第三方传 `online=1` 整个请求 422；而仓库的 `serde_flex::de_opt_bool` 注释里就写着"只认 bool 会 422" —— **SY 端点违反了自己的约定**。现两处都改用 `de_opt_bool`（接受 `true/false/1/0/on/yes/no`），前端传 JS 布尔**向后兼容**。**③P3 `/api/sy/camera/list/ids` 的 OpenAPI 缺 401 响应声明**（声明了 `security` 却只有 200），已补。另核出全仓 **99 个端点**同样缺 401 声明（文档约定问题、非功能缺陷；平台侧调用方是自家前端），本轮只在第三方对接面补齐 | 24 个 SY 端点**运行时**逐条审计：无一鉴权全部 401、有鉴权全部返回 `{code,msg,data}` 信封；OpenAPI 逐条核对（`security` 齐全、401 齐全、**无误渲染成 `path` 的参数** —— 此前担心的"全限定路径导致 utoipa 退化"经实测**不成立**，23 个 SY 端点的参数都正确渲染为 `in:query`）；新增 2 条回归测试（非法查询串必须回 JSON 信封；`online` 必须同时接受 `true/false` 与 `1/0`）。全量 `cargo test --no-fail-fast` **874 通过 / 0 失败**（lib 809 / 集成 65）；三方言构建**零告警**；`scripts/dialect_smoke.py` 三方言都只剩 2 项"预期失败"；全量 Playwright 81/81。**过程教训（同样重要）**：中途出现过一次「门禁全绿但新测试没跑」—— cargo 判定二进制「已最新」，而产物**不是**当前源码编译出来的（`cargo test --lib router::tests` 跑出 17 条，但同一份源码 `--list` 只有 15 条、`strings` 查不到测试名）；`touch src/router.rs` 强制重编后立刻恢复。**「873 通过」实际没跑到新增的 2 条测试**，差点把"未验证"当成"已验证"写进台账 —— 门禁数字必须能被独立复算 |
| M4 代码审查轮五（**仅自查**，未完成独立复核） | 对**第四轮那 4 个提交**继续复查时，原计划的两路独立 verifier **因 CPU 占用过高被中止**（各自在跑 `cargo test` 全量重编译，两个 `rustc` 吃满两个核 + 驱动它们的运行时进程约 180%；实测应用自身的 Docker 容器几乎不占 CPU），所以本轮**只有自查结论、无独立交叉复核**，置信度比前四轮低一档。自查发现并修了 1 个 P2：**第四轮加的「复查会话是否已复活」是恒真的空操作** —— 持着 `sessions` 锁时谁也进不来往 `map` 里插会话（`process_jt_message` 的 `map.entry().or_insert_with` 也要拿这把锁），而那些 addr 刚被我们 `remove` 过，所以这行**永远不删任何东西**。留着一行「看起来像有保护、实际什么都不做」的代码比没有更糟 —— 后人会以为「复活窗口已被复查覆盖」，而真正的保护是**合并作用域**本身 → 删掉该行并改写注释说清这一点。锁序复核：`sessions → terminal_addrs` 与既有 `remove()` 一致、全仓无反向嵌套（`is_terminal_online` 的 `terminal_addrs` 锁在 `get_terminal_addr` 函数内即释放，不适用 Rust 2021 的 `if let` 临时量规则）→ 不成环。**中止前的交叉验证**：被中止的台账核验 verifier 已在多个历史提交上跑全量测试，与本台账数字**逐一吻合**（`f2b2c64` 851 / `ed37680` 863 / `f1b2bee` 869 通过 / 0 失败） | `cargo fmt --check` 通过；全量 `cargo test --no-fail-fast` **872 通过 / 0 失败**；三方言构建**零告警**；`scripts/dialect_smoke.py` 三方言都只剩 2 项「预期失败」；全量 Playwright **81/81**（真实 WebRTC：ICE=connected、frames=3、bytes=6159）。删除端点四个请求体边界（空 body / 缺 ids / 语法错误 / 3MB 超大 body）与 OpenAPI 契约在真实实例上逐条实测。**未完成的核验**：JT1078 锁序与条件写的独立复核、台账 B17~B20 逐条代码对照、本轮改动的变异测试 |
| M4 代码审查轮四（复查第三轮的修复） | 对**第三轮那 5 个提交本身**又做了一轮审查（**两路独立 verifier** + 自查），共查出 **5 个问题**（1×P1 / 2×P2 / 2×P3），**全部已修**。两个 P1 都在第三轮：**①「置终端离线」的条件写是空条件** → `deadline` 取在 DB 写**之前**（而摘会话在更早），期间到达的心跳其 `update_time` 落在 deadline **之前** → 条件成立 → **活着的终端被写回离线**；加上 `update_time` 与 `deadline` 都是**秒级**精度，同一秒的心跳同样成立 —— 这个"保护"行为上**完全等价于无条件写** → 现把 `deadline` 前移到**摘掉会话的那一刻**、比较改成**严格小于**（同秒心跳落到安全侧，代价只是晚一个清理周期）；**②第三轮那条测试"测反了"** → 夹具把 `update_time` 写成"插入那一刻"，与 `deadline` 同一秒 → `<=` 成立 → 测试通过；**变异测试实测：只把实现改成正确形态，这条测试 25 次里红 21 次（84%）** —— 它把 bug 当成期望行为固化了，谁按正确方式修 CI 就红 → 现夹具改为 `now-2min` 并补同秒用例。两个 P2：**③`phone_number` 重复行 → "取哪一行"不确定**（读侧无 `ORDER BY`，postgres 返回物理扫描顺序的首行、心跳重写后还会翻转；写侧 `UPDATE` 改**所有**重复行）→ 恰好取到空码行 → 判定"没配置" → 生成随机码 → **运维配的码被静默抹掉**（实测复现）→ 读侧改为「优先取真配了码的那条 + `ORDER BY id`」；**④B19 ⑦ 的根因陈述是错的** → sqlx 0.7.4 的 `fetch_optional` 多行时**静默返回首行**，根本不存在 "expected at most one row" 这个错误串，那条不成立的断言会**主动误导**后来人以为"重复行已被兜底" → 代码注释与台账都改写。两个 P3：删除端点的**空 body** 从"422报错"变成"200 但一条都没删"（看起来成功、实际没删，且与 `{}` 同形无法区分）→ 现在空 body/缺 ids/空数组一律回 `code:400`；**body 超 2MB 仍是裸文本 413**（`Bytes` 仍受 `DefaultBodyLimit` 保护，超大 body 不会被整个读进内存，但拒绝发生在提取器内）→ 改用 `Result<Bytes, BytesRejection>` 接住；错误文案截断到 200 字符（serde 的 `invalid_type` 会把整个输入串带进 `Display`，100KB body 能回出 100KB 响应）。另修：摘会话后**在同一把锁内复查会话是否已复活**（否则活终端会丢 `terminal_addrs` 映射 → **命令下发被拒**直到下一个心跳）；注册路径去掉重复的一次读库 | 定向 Rust 单测 48 个（seq_sync 5 + sy_contract 16 + serde_flex 9 + api_key_expiry 4 + cloud_record 过滤 1 + jt1078 鉴权 8 + jt1078 清理 3 + 删除端点 2）全部通过； 全量 `cargo test --no-fail-fast` **872 通过 / 0 失败**；三方言构建**零告警**；`scripts/dialect_smoke.py` 三方言都只剩 2 项"预期失败"；全量 Playwright 通过。**本轮用了变异测试**验证新测试不是空断言：去掉「优先取有码的行 + ORDER BY」→ 重复行那条用例变红（生成随机码而非运维配的码）；把"deadline 前移 + 严格小于"改回去 → 第三轮那条测试 84% 变红。**教训**：新写的回归测试要**自己先变异一遍**，本轮就有一条测试在写完时是"测反了"的 |
| M4 代码审查轮三（复查第二轮的修复） | 对**第二轮那 9 个提交本身**又做了一轮审查（**两路独立 verifier** 分别审 `serde_flex`+`sy_contract`+`cloud_record`+`stub`、`jt1078`+`sip`，外加自查），共查出 **6 个问题**（2×P1 / 2×P2 / 2×P3），**全部已修**。两个 P1 都是**第二轮引入的回归**：**①录像过滤的边界校验只认 `_`** → 仓库实际往 `gb_cloud_record.stream` 写了**四种**形状（`_` / `/` / `$` / JT1078 的无分隔符纯号码），`record_info` 与 JT1078 通道 0 的录像被**静默整段过滤掉**（三方言实测一致；平台 UI 的"设备/通道"输入框与第三方 list-url 都会"少查数据但总数看着正常"，全程无报错）→ 分隔符放宽为 `IN ('_','$','/')` + 纯号码兜底；**②`cleanup_once` 在 `self.sessions` 锁内做 DB 往返** → 这把锁是**所有**入站 JT1078 报文的必经锁（`process_jt_message` 一进来就拿），而 Rust 的 `MutexGuard` 析构作用域是语句块、不是"最后一次使用点" → 实测 DB 写被占锁时阻塞 **5.29s**，连接池耗尽按 sqlx 默认 `acquire_timeout` 可到 **30s/终端**，一个后台清理任务能掐住**整个 JT1078 信令面** → 锁作用域收窄、DB 写全部移到锁外。其余：平台删除端点回**裸文本 422**（改契约信封）、`resolve_channel_pk` 在 id 形态冲突时**静默选错通道**（回 400）、锁修复引入的 **TOCTOU**（清理与心跳之间终端又有活动 → 在线终端被写回离线 → 改**条件写**）、鉴权码**读失败**被当成"没配置"而**覆盖运维配置的码**、`phone_number` 无唯一约束致重复行读取报错（两个按 phone 的读取加 `LIMIT 1`）、`sy/test` issues 把同一件事说两遍、`register_time`（协议来源）与 `update_time`（UTC）基准不同 | 定向 Rust 单测 38 个全部通过；全量 `cargo test --no-fail-fast` **868 通过 / 0 失败**；三方言构建**零告警**通过；`scripts/dialect_smoke.py` 在 pg / mysql / sqlite 三方言都只剩 2 项"预期失败"；全量 Playwright 通过。**在真实环境验过的**：`seq_sync` 的标识符转义在**真实 postgres** 上把 `"MixedSchema"."GB_Mixed"`（带引号大写名 + 非 public schema）成功发现并推进、插入不再撞主键（此前被白名单**静默跳过**）；录像过滤的新边界 SQL 在**真实 postgres 与 mysql** 上逐条比对；JT1078 用**仓库自带模拟器**实测了"写库失败 → 注册回 result=1 → 终端自动重试 → 数据库恢复后注册成功并拿到鉴权码"的全链路（把**永久锁死**变成**可恢复失败**）。**教训**：**第三轮仍然挖出了第二轮引入的两个 P1**，而且都藏在上一轮**新写的注释与前提**里（"流名规范形状是 `{deviceId}_{channelId}`"、"把 DB 写放进 cleanup 里"）——"上一轮说对了"的假设每轮都要重新检验 |
| M4 代码审查轮二（复查第一轮的修复） | 对本分支**第一轮的 7 个提交本身**又做了一轮审查（**三路独立 verifier** 分别审 `sy_contract`+`cloud_record_extra`、`seq_sync`+`jt1078`、`device_result`+API Key 前端，外加自查），共查出 **17 个问题**（6×P1 / 5×P2 / 6×P3）—— **16 个已修**，1 个（取消收藏的"假成功"）经自查**推翻**： 仓库自带的 `authenticated_collect_roundtrip_updates_business_storage` **明确断言重复删除要回 `code:0`**， 即 **DELETE 幂等是有意契约**（与 add 侧的 `already_collected` 断言配对），改动已回退。其中最要紧的三个：**①`serde_flex` 的 `Float` 分支用 `f as i64` 饱和转换** → 超过 `i64::MAX` 的 JSON 整数（20 位国标号 3.4e19）静默变成 `9223372036854775807`，一个**根本不存在的编号**，`DELETE /api/cloud/record/delete` 的 `{"ids":[34020000001320000001]}` 会删错 → 新增 `U64` 变体保住精度、超出 `u64::MAX` 改**报错**（f64 已丢原始字面量），`de_opt_i64`/`de_opt_bool`/`de_opt_i64_vec` 同步收紧；**②`el-date-picker` 默认可编辑** → 用户输入走 dayjs **非严格**解析，非法日期要么被**归一化**成另一个合法日期、要么被**静默丢弃**成"永不过期"，**第一轮新加的 400 保护在 UI 上根本触发不到** → 加 `:editable="false"`（只能从面板选）+ 格式校验兜底；**③`resolve_channel_pk`「能 parse 成 i64 就当主键」** → 19 位及以下的数字串（含去零的 20 位国标号）被当内部主键，`camera/update` 回 `code:0`（"改名成功"）而**什么都没改** → 改为**国标号优先 + 两分支都校验存在性**，查不到统一回 0。其余：SY collect/delete 的 OpenAPI 契约被改坏（`in:path` 必填参数）+ 无 body 回裸 415 文本、JT1078 鉴权码写库失败仍下发导致**终端永久锁死**（改为写不进去就不下发、注册回 result=1，失败**可自愈**）、过期时间按 UTC 解释**偏移 8 小时**、`sy/test` 的 `database` 标志误判（媒体节点表坏掉≠数据库不可读）且失败计数改 `null`、录像过滤**无分隔符边界**致截断设备号**跨设备误命中**、取消收藏对未收藏的录像回**假成功**、JT1078 超时不置 `status=false`（"粘 true"，超时终端仍在线可下发）、`seq_sync` 的标识符白名单把**异名表静默跳过**（改为转义）、4 个死代码警告清零、PendingGuard 下沉到 SIP 层覆盖注册窗口、断开 `device_result`↔`device_stub` 模块环、提交信息与注释里的**不实宣称**改写、e2e 浮层**空断言**加固（先断言可见再断言隐藏）、jt1078 时间写入三种格式统一 | 定向 Rust 单测 34 个（seq_sync 5 + sy_contract 15 + serde_flex 9 + api_key_expiry 4 + 录像过滤 1）全部通过；全量 `cargo test --no-fail-fast` **863 通过 / 0 失败**（比上轮 +12）；三方言构建**零告警**通过；`scripts/dialect_smoke.py` 在 pg / mysql / sqlite 三方言都只剩 2 项"预期失败"；全量 Playwright **81/81**。**纠正了两处上一轮写错的根因**：`serde_flex` 的变体顺序**不是**国标号溢出的原因（serde 的 `deserialize_integer` 对字符串直接返回 `invalid_type`，实测两种顺序输出完全相同），真正的原因是 `de_opt_i64` 对字符串做 `parse::<i64>()`；日期选择器换成 `el-date-picker` 也**并没有**让非法日期输不出来。**教训**：审查自己上一轮的修复时，**默认假设「上一轮说对了」会漏掉真问题**——本轮两个最严重的缺陷，恰恰都藏在上一轮"已修"的说明里 |
| M4 代码审查轮（v2.0 改动复查） | 对本分支改动做了一轮代码审查（两路独立审查 + 自查），修掉 12 个确凿问题：***①录像列表的设备/通道过滤落在 `app` 列上*** → `list-url?deviceId=…` 恒 0 行，"按设备/通道查录像"从来就没工作过（平台端点与 SY 别名都受影响），改为走 `CloudRecordFilter` 按 `stream` 前缀匹配并给 `count` 加上限；***②SY 的 collect/delete（DELETE）入参与平台不一致*** → JSON body 被忽略、收藏根本没删掉，两个方法现在共用 `clear_collect`；***③SY 的 camera/one\|camera/update 只收数字主键*** → 20 位国标号触发 i64 溢出、返回裸 HTTP 400 文本（非契约信封），现在字符串主键与国标号都收；***④`/api/sy/test` 没做管理员校验*** → 部署拓扑泄露给普通用户，按仓库规约与平台同类诊断口补齐；***⑤`sy/test` 计数 `unwrap_or(0)` 吞错*** → 可报出 `ok:true` 的自相矛盾结论，改为逐项记 `issues` 并让 `ok=false`；***⑥API Key 过期时间写错会静默变成"永不过期"*** → 本该过期的凭证永久有效，改为 400 业务错误，前端也从文本框换成 `el-date-picker`；***⑦`seq_sync` 把序列往回拨*** → postgres 的 `nextval` 非事务性，序列领先 `MAX(id)` 是常态，回拨会让***已发放的 id 被重复使用***，而本 schema 没有任何外键，残留引用会静默挂错行 —— 改为***只前进不后退***；***⑧序列同步硬编码 `public` schema*** → 非 public 部署下静默失效；***⑨`MAX(int4)` 按 i64 解失败*** → 推进步骤整条报错（与本仓库其它 INT4 坑同源）；***⑩JT1078 鉴权路径调用了带写副作用的取码函数*** → 库里没配置时会现生成随机码并与终端回送的码比对，必然不匹配、终端永久锁死，改为只读 + 仅注册时签发；***⑪JT1078 会话超时不清理鉴权状态***；***⑫`device_stub` 录像控制仍留着一份重复实现***（"收敛到一处"此前只是宣称） | 定向 Rust 单测 17/17（seq_sync 判定逻辑 4 + sy_contract 13）；全量 `cargo test --no-fail-fast` ***863 通过 / 0 失败***（比上轮 +12）；三方言构建***零告警***通过；`scripts/dialect_smoke.py` 在 pg / mysql / sqlite 三方言上都只剩 2 项"预期失败"；全量 Playwright 79/79。***教训***：这 12 个问题***绝大多数是与方言无关的逻辑缺陷***（SY 别名过滤错列、collect/delete 入参、管理员校验、吞错、国标号主键、API Key 过期时间静默放行、JT1078 取码写副作用、录像控制重复实现），任何方言下都会错，只是***没有测试覆盖到***——它们是***读代码审查***（两路独立 verifier + 自查）发现的，不是压测或冒烟跑出来的。只有 ⑦⑧⑨（`seq_sync`）这一类才是真正只在 postgres 炸的类型/schema 陷阱，需要真实实例才能复现。 |
|---|---|---|
| M4 跨方言类型/宽度不匹配（postgres） | 在***真实 PostgreSQL*** 上跑后端时抓到 5 类只在 postgres 炸的问题（sqlx-postgres 严格校验类型，mysql/sqlite 宽松）：① postgres 的 `serial` 主键是 ***INT4***，而 mysql/sqlite 是 64 位，Rust 侧按 `i64` 解 INT4 列直接报错 —— 命中***录像计划调度器***（云录像计划每一轮都失败）、录像计划通道列表、报警列表/详情；② `gb_device_channel.parent_id` 是 ***VARCHAR*** 却绑成 `i64`，postgres 报 `COALESCE types bigint and character varying cannot be matched`，且这是***解析期***失败，***哪怕不传 parentId 通道编辑也整个 500***；③ 初始化 SQL 用显式 id=1 播了 admin 用户/角色，而 `serial` 序列停在初始值（`is_called=false`），***第一次***新建用户/角色就撞主键；④ postgres 里 `SELECT 1` 的字面量是 INT4，`role_exists` 按 i64 解 → ***新建用户必 500***；⑤ 审计表只有 sqlite 分支建了 `elapsed_ms`，postgres/mysql 没有 → 每个被审计请求先失败一次再回退（***每请求一条 ERROR***），请求耗时也没落库。现新增 `dyn_where::bigint_col`（postgres 侧显式 `::bigint`）、`db::seq_sync::sync_serial_sequences`（***每次启动***把所有 `serial` 序列推到 `MAX(id)`，已装的库同样受益）、`role_exists` 改用 `SELECT EXISTS(...)`、审计表补 `elapsed_ms` 建表列与 `ALTER TABLE` 补列 | 真实 PostgreSQL 16 与 MySQL 8 容器（并回归了默认方言 SQLite）：仓库自带的 `scripts/dialect_smoke.py` ***三个方言（pg / mysql / sqlite）都只剩 2 项"预期失败"***（CSV 导出不是 JSON、proxy/start 指向不存在的 RTSP 源）；***冒烟脚本已补上 `role/add`、`user/add`、`channel/add\|update\|delete`、`device/add\|update\|delete`***（此前未覆盖，正是这些坑长期没人看见的原因）；其中 `channel/update` 还断言***只改名称时 `manufacturer` 不被清空***（COALESCE 语义）；复现 (3)：把序列复位成 `setval(seq,1,false)` 重启后端 → 自动被推到 `MAX(id)`，随后新建角色/用户都成功建出 id=2；全量 Playwright 在 postgres 上从 ***72/79 → 79/79***；逐个打***全部 270 个安全 GET + 92 个安全 POST 端点***（三个方言各一遍），均再无任何 SQL 错误；另按 OpenAPI schema 自动造 body 扫了***全部 121 个写端点***（JSON / form 两种编码各试），三方言均为 0；后台循环亦干净；通道编辑实测只改名称后 `manufacturer`/`channelType` 未被清空；审计日志修复后 postgres 不再新增 `column "elapsed_ms" does not exist` 的 ERROR，审计行的 `elapsed_ms` 也有值了。全量 Rust 单测通过，`cargo fmt --check` 通过。***教训***：`cargo test`（默认 sqlite）永远发现不了这一类问题，方言冒烟必须对真实 pg/mysql 跑 |
| M4 全量浏览器回归（本轮复验） | 本轮改动（SY 契约端点、设备命令结果、API Key 管理页与过期清理、JT1078 终端鉴权、通道弹窗停流竞态）跑完后，用**真实 ZLM + 持续在线的 SIP Mock**复跑全量 Playwright：79/79 通过、0 失败、0 跳过（含 WebRTC 真实媒体：ICE=`connected`、解码 1 帧、5154 字节）。非媒体用例单独复跑 62/62 通过 | 本机拓扑：Docker Desktop 上真实 ZLM（bridge，发布 UDP 8000）+ 隔离 SQLite 后端 + Vite 前端 + ffmpeg SIP Mock（设备 `34020000001320000001`，`--send-rtp`）。**踩到的环境坑已定位并写进 `e2e/README.md`**：`config/application.toml` 里 `[[zlm.servers]]` 的 `ip` 与 `rtc_extern_ip` 是按某台开发机写死的（`192.168.3.88`），本机 LAN IP 实为 `192.168.3.149` —— 用旧值时 WebRTC 的 ICE 候选不可达、`iceConnectionState` 永远停在 `checking`，**表现极像 WebRTC 实现坏了**；改用标量环境变量 `GBSERVER_ZLM_PRIMARY_IP` / `GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP` 覆盖后 ICE 立即 `connected`。另外目录需先用 `/api/device/query/devices/{id}/sync` 拉取，否则通道级用例因无通道而失败。**真机与目标 Linux Compose 部署仍未验证** |
| M3 JT1078 终端鉴权（C3） | 0x0102 按 JT/T 808 语义改为**终端鉴权**（此前被误当"终端属性上报"解析，正文结构完全不同，鉴权码一直收不到、解析出的字段也无人使用）。平台回 **0x8102**（应答流水号 + 结果）。注册应答 0x8100 不再写死字面量 `"GBServer"`：优先下发 `gb_jt_terminal.auth_code`，未配置则**生成一个并入库**，保证"下发的"与"存的"是同一个值。新增强制/宽松两档 `jt1078.auth_required`（默认宽松；也可用 `GBSERVER__JT1078__AUTH_REQUIRED=true`）—— 强制档下未通过鉴权的终端只入库元数据、不置为在线 | 定向 Rust 单测 11/11：鉴权码解析（去 NUL 填充 / 去空白 / 拒空）、0x8102 正文与帧的 msg_id、注册应答下发的是库里配置的鉴权码而非 `"GBServer"`、未配置时平台生成并落库且下发值与库存值一致、0x0102 鉴权码对→结果 0 并记为已鉴权 / 对不上→结果 1 且不记为已鉴权、强制档未鉴权不在线鉴权后才在线、宽松档不鉴权也能在线。仓库里三处把 0x0102 记成"实时音视频"的文档（含模拟器）已一并更正为终端鉴权。**真终端仍未接入**，0x0102 的实际报文以真机为准 |
| M3 API Key 管理界面与过期清理 | 新增前端管理页 `/#/apiKey`：列表（密钥恒为掩码）、新增、备注、启用/停用、重置密钥、删除、过期状态展示；非管理员看到"需要管理员权限"而不是空列表。真实密钥只在新增/重置时展示一次并可复制（后端列表只给掩码，页面上不得回显）。同时补上 C4：过期 API Key 记录此前零引用清理，现由后台每小时清理一次（启动 30 秒后跑首轮） | Playwright 2/2 通过，且验证的是**密钥真的能用**：新建的 Key 调 `X-API-Key` 受保护接口返回 200；停用后 401、启用后恢复 200；重置后旧 Key 401、新 Key 200；删除后 401；过期 Key 直接 401；列表里的密钥是 `***` 且不含真实值。smoke 用例新增 `apiKey` 页面，26/26 通过。Rust 单测 2/2：过期清理只删过期行，未过期与"永不过期"都保留，无过期行时删 0 条。前端类型检查与生产构建通过。真实对接方尚未接入，接入场景未验证 |
| M2 其余控制入口的结果语义 | 远程启动、报警复位、强制关键帧、看守位、拉框放大/缩小、基本配置与视频参数下发此前只回 `result: "command sent"`，既无 `sipSent`/`deviceResult` 也无法等待设备回执；现统一返回发送状态与设备结果，并支持 `waitResult=true` 区分 `confirmed`/`rejected`/`unconfirmed`。同时把此前分散在 4 个文件 7 处的"发送 → 等回执 → 解释 Result"抽到 `src/handlers/device_result.rs`，状态取值只有一份定义；`i_frame` 与 `home_position` 此前在 OpenAPI 里没声明任何查询参数，现已补上 | 定向 Rust 单测 5/5：结果合并只追加字段不动既有字段、`not_sent` 同时表达"没发出去"与"没有设备结论"、7 个新覆盖入口在无 SIP 服务时返回错误且**不**给出设备结论（不再谎报已发送）、共享发送函数在设备未注册时返回失败而非假装成功。全量 `cargo test --no-fail-fast` 通过（762 通过 / 0 失败 / 3 忽略）。本机隔离 SQLite 后端实测：7 个入口在设备不在线时均返回 `设备不在线` 而非成功，传输模式在"库已保存、设备离线"时如实返回 `sipSent=false` + `deviceResult.status=not_sent` + `sipError`。设备在线并回执的路径此前已由 SIP Mock 覆盖，本轮未重复取证；真机未验 |
| A1 中亿视图 SY 契约端点 | 契约清单 10 条端点全部可路由：`/api/sy/*` 由 13 条增至 23 条。新增 `camera/one`、`camera/update`、`push/play`、`push/play-without-check`、`record/collect/add`、`record/collect/delete`（GET+DELETE）、`record/list-url`、`record/zip`、`forceClose`、`test`。全部按「复用已有实现、只加前缀别名」实现，不重写业务逻辑；`push/play` 与 `push/play-without-check` 的区别是平台侧前置校验（设备已登记 / 通道归属 / 设备在线）—— 但要说准确：点播链路自己也做同样三项检查且都在 INVITE 之前，所以**两个端点都不会对未知目标发 SIP**，差别只在错误文案与检查顺序；`sy/test` 只回报就绪度（版本、计数、布尔、问题列表），不回报节点地址与密钥 | 定向 Rust 单测 10/10：SY 别名与平台实现返回同一条通道、缺 id 返回 `data=null`、GET 查询参数更新落库生效、缺 id 拒绝且不落库、未登记设备 / 离线设备 / 通道不属于该设备三种前置校验均被拦下、自检报告不谎报就绪。路由层测试：10 条新路径未登录均返回 401（不是 404），`sy/record/collect/delete` 的 GET 与 DELETE 都能进鉴权层（不是 405），`test_every_documented_path_is_routable` 通过；OpenAPI 路径总数 419 → 429。本机隔离 SQLite 后端实测：`list-url` / `forceClose` / `collect/add` 的 SY 前缀与平台端点响应逐字节一致，未登录 401，`push/play` 与 `push/play-without-check` 均正确进入点播链路（失败原因指向 ZLM 节点与流 ID）。对接方真实契约样例仍未取得，字段级对齐属未验证 |
| M4 通道弹窗停止结果 | 通道播放弹窗不再吞掉 `/api/play/stop` 的失败并显示“已停止”；失败保留重试状态，成功后关闭不再重复发停止请求，直接关闭活动弹窗只发一次；**关闭先于起流响应到达时，迟到的流也会被立即停掉**（此前会泄漏一条无人观看的 SIP 会话与 ZLM 收流端口） | Chromium 回归用模拟的停止失败与成功响应先复现失败后 UI 仍显示“空闲”且重复发送 4 次，修复后失败可重试、成功提示与关闭请求计数均正确。迟到的起流响应另有两条用例分别覆盖“关闭在起流之后被观察到”和“关闭在起流之前被观察到”两种顺序：后者在修复前停止请求数为 0（流泄漏），修复后为 1；浏览器控制台时序追踪确认关闭观察点确实先于起流响应。前端类型检查及生产构建通过。此项验证的是浏览器响应处理，真机停流仍按 M4 验收 |
| M2 回放对话 CSeq 顺序 | 回放 INFO 与停止 BYE 从同一活动对话原子分配递增 CSeq；回放发送串行化，避免并发控制复用或乱序发送；停止时先发 BYE 再关 ZLM，防止关流 Hook 抢先终止 SIP 会话；发送失败也不复用已分配序号 | 定向并发单测覆盖两次分配得到不同序号、错误设备和结束中的对话被拒绝；隔离 SQLite 后端 + 真实 ZLM + SIP Mock 并发发出四条倍速与一条暂停，Mock 收到 INFO 序号 `2,3,4,5,6` 且对话有效，随后 BYE 序号递增并通过设备侧校验。真机待复验 |
| M2 回放控制对话定位 | 回放控制仅使用已登记流的准确 Call-ID，要求对应 SIP 对话仍为活动回放且具备双方 tag；不再向不存在的对话发送独立 INFO，也不会误选同通道直播会话 | 定向单测覆盖直播混入、错误 Call-ID、错误设备和已终止回放；隔离 SQLite 后端 + 真实 ZLM + SIP Mock 成功启动回放，暂停 INFO 的 Call-ID 与双方 tag 被 Mock 校验有效，HTTP 仅返回 `sipSent=true`。真机对话内执行待验收 |
| M2 回放控制发送语义 | `/api/playback/{pause,resume,speed,seek}` 与 `/api/common/channel/playback/{pause,resume,speed,seek}` 共用目标解析和 SIP 发送检查；发送失败时不预先改动本地会话，成功时新增 `sipSent=true`、`deviceResult.status=sent`；旧状态字段标为 `statusSource=local_requested` | 无 SIP 的定向测试先复现公开暂停误返成功并篡改本地状态，修复后两组共 8 个控制动作均返回错误且会话原值不变；先前 Mock 独立 INFO 路径曾通过，但现已移除，只有活动回放对话才可下发。真机执行仍待验收 |
| M2 通用通道控制发送状态 | `/api/common/channel/front-end/*` 的共享发送响应保留 `code/msg`，新增 `data.sipSent=true` 与 `data.deviceResult.status=sent`；巡航、扫描、看守位、拉框等 14 处文案由“成功”改为“命令已发送”，23 个 OpenAPI 示例同步 | 旧后端对聚焦命令返回 `code=0` 但无发送状态，新脚本先失败；修复后真实后端 + SIP Mock 的聚焦、预置位、看守位 HTTP/SIP 断言及全量控制回执脚本通过。定向 Rust 测试 16/16、全量 811 通过；实际 OpenAPI 看守位示例含相同字段。此兼容入口只报告发送状态，真机仍待验收 |
| B12 后端流数去重 | ZLM `getMediaList` 同一路流按协议返回多行；节点选路负载、Hook 活跃流指标和 flow report 落库统计统一按 `(vhost, app, stream)` 计数 | 单测覆盖 5 个协议行计为 1 路、不同虚拟主机不合并及空列表；本机真实 ZLM 推入临时 RTMP 流后 `getMediaList` 返回 4 行（fmp4/rtmp/rtsp/ts），实际只有 1 路流。真机与目标部署待验收 |
| M2 批量设备控制结果 | `/api/device/batch/control` 保留 `success/failed` 作为 SIP 发送统计，逐设备增加 `sipSent` 和 `deviceResult`；`ptzStop`、`reboot` 可用 `waitResult=true` 等待最多 5 秒的设备回执；查询类命令明确拒绝执行等待 | 本机真实后端 + SIP Mock：两种批量命令的即时发送、确认、拒绝、无回执均通过；同一脚本中的单设备控制重复和迟到回执场景通过；不存在设备返回 `not_sent`，三种查询命令的 `waitResult=true` 均被拒绝。仅覆盖 Mock，真机待验收 |
| M2 批量等待并发 | 批量控制最多并行处理 16 台设备，仍按请求顺序返回结果；单设备 5 秒回执等待语义不变 | 同一 SIP Mock 脚本中，两条无回执的重启命令在旧实现耗时 10.02 秒并触发测试失败；有界并发后为 5.01 秒、两条均 `unconfirmed` 且 SN 不同。仅覆盖本机 Mock，真机待验收 |
| Rust 测试 | `cargo test --lib`：**871 通过 / 0 失败**（2026-10-25 @ `7b143db`）；真实库专项 **11 通过**（PG 16 / MySQL 8 容器） | 三方言真实库实例 + 内存 SQLite；真机仍待复验 |
| M4 Compose ZLM 配置加载 | Compose 的 `GBSERVER__ZLM__SERVERS__0__*` 会让配置库把节点数组解析成 map，启动时报 `invalid type: map, expected a sequence`；改用独立标量环境变量覆盖首个 ZLM 节点。SQLite Compose 同时对齐 ZLM `8080` 端口、只读配置文件及录像/截图持久卷 | 定向测试先复现旧变量导致配置加载失败，新变量的节点 IP、HTTP 端口、Hook 地址、RTC 地址及空 RTC 值清除均通过；主、mac 叠加、SQLite 三套 Compose 展开值核对通过。2026-10-18 PostgreSQL arm64 镜像重新构建，用隔离库和 Compose 同款标量变量启动容器，健康检查 healthy，库中节点 `192.0.2.10:18082` 与 RTC 地址一致；全量 Rust 测试 806 通过。SQLite ZLM 媒体闭环的后续证据见下方；目标部署仍待验收 |
| M4 PostgreSQL 容器媒体闭环 | 设备读取时将 PostgreSQL `COUNT(*)` 转成 `INTEGER`，与 `Device.channel_count` 匹配；Catalog 单条与批量写入补齐非空来源字段，批量写入使用表的真实唯一键并为可选通道类型取默认值 | 隔离 PostgreSQL 库定向测试先复现设备解码 `INT8/INT4` 不匹配、Catalog `data_type` 非空约束、批量 `ON CONFLICT` 目标错误及空 `channel_type`，修复后 2/2 通过。重新构建 arm64 后端镜像，容器发布 HTTP 18080 与 SIP UDP/TCP 5060，连接真实 ZLM + 宿主 SIP Mock：点播、有效 BYE、停止后不重连脚本通过；下载得到 26,098 字节 MP4，后端 Range 读取文件头通过；Chromium `playUrls.spec.ts` 1/1，实际拉到 FLV 字节。默认特性 Rust 全量测试 806 通过、0 失败、3 忽略。此轮不是目标 Linux Compose 部署或真机；容器 WebRTC 专项结果见下一行；MySQL/SQLite 通道写入的后续结果见下方 |
| M4 容器 WebRTC 媒体闭环 | 当前 `v2.0` 代码重新构建 PostgreSQL arm64 后端镜像，使用隔离 PostgreSQL 库与 Redis DB 15，连接真实 ZLM；宿主 SIP Mock 完成 401 注册与单通道 Catalog 同步 | Chromium `E2E_REQUIRE_WEBRTC=1 ... tests/webrtcMedia.spec.ts --project=chromium` 1/1 通过；浏览器调用后端 WebRTC 播放接口，SDP 协商成功，ICE 为 `connected`，收到 6159 字节并解码 3 帧。此证据覆盖本机 Docker Desktop 桥接拓扑；真实设备与目标 Linux Compose 拓扑仍待验收 |
| M4 SQLite 容器媒体闭环与首次建库 | 使用当前代码构建 SQLite arm64 镜像，隔离 SQLite 命名卷与真实 ZLM，后端发布 HTTP 18080、SIP UDP/TCP 5060；镜像预置 `/var/lib/gbserver` 为运行用户所有，供新卷首次初始化 | 旧镜像全新卷为 `0:0 755`，非 root 用户写入失败；修复后全新卷为 `10001:10001 755`，无需人工改属主即自动生成数据库且健康接口可达。SIP Mock 完成注册与单通道目录同步；Chromium FLV 实拉 1/1、WebRTC 1/1（ICE `connected`、3 帧、6159 字节）；下载产生 58,877 字节 MP4，点播停止收到有效对话内 BYE，停止后 11 秒未重连。此证据覆盖本机 Docker Desktop 桥接拓扑；目标 Linux Compose 与真机仍待验收 |
| M4 全量 Chromium 与录像计划时区 | 录像计划按后端容器 `Local::now()` 调度；主、mac 叠加及 SQLite Compose 给后端与 ZLM 统一设置默认 `TZ=Asia/Shanghai`，可由 `GBSERVER_TZ` 覆盖。SY 搜索用例以不存在的关键字作负向断言，不再要求测试库有两个以上通道 | 隔离 SQLite 容器为 UTC、宿主为北京时间时，72 项中 `cloudRecord` 因计划错开 8 小时未产新 MP4，SY 搜索因单通道假设失败，其余 68 通过、2 依赖用例未运行。仅给后端设置 `TZ=Asia/Shanghai` 后，`cloudRecord` 3/3，新增 117,413 字节 MP4，Range 播放与删除通过；SY 4/4。三套 Compose 展开均显示后端与 ZLM 同时为 `Asia/Shanghai`；最终完整 Chromium E2E 72/72 通过，其中 WebRTC ICE `connected` 并解码视频帧。此证据仍为本机 Docker Desktop + SIP Mock，不代替目标 Linux 部署与真机 |
| M4 三方言 Catalog 写入 | `batch_insert_channels` 与 `batch_upsert_channels` 在 SQLite、PostgreSQL、MySQL 中均填充 `data_type=0` 和父设备主键 `data_device_id`；可选 `channel_type` 为空时写 0。MySQL 单条 Catalog upsert 同样补齐必填字段 | SQLite 使用仓库生产初始化 SQL 的内存库，单条/批量更新/批量插入 1/1；PostgreSQL 16 隔离库的设备读取及三种写入 2/2；MySQL 8 隔离库三种写入 1/1。MySQL 测试先复现 `Field 'data_type' doesn't have a default value`，SQLite 测试先复现 `NOT NULL constraint failed: gb_device_channel.channel_type`，PostgreSQL 批量插入先复现同类约束错误；修复后均核验 `data_type`、`data_device_id`、`channel_type` 实际落库值。`cargo test --no-fail-fast --locked` 807 通过、0 失败、3 忽略，`web/npm run build` 通过；目标部署和真机仍待验收 |
| M4 容器 SIP 与媒体可达地址 | Compose 要求填写设备可达的 `GBSERVER_SIP_ADVERTISE_IP`，后端用它生成 SIP Via/Contact/SDP；`sip.bind_ip=0.0.0.0` 让容器内 UDP/TCP 仍监听所有网卡。主 Compose 和 SQLite Compose 均发布 `5060/udp` 与 `5060/tcp`；ZLM 节点地址采用浏览器可达的宿主 IP，桥接部署的 RTC 候选也采用该地址 | `docker compose config` 核对主、SQLite、mac 叠加配置均输出正确 IP 与双协议 5060；缺少通告 IP 时 Compose 明确拒绝。SIP 配置解析定向测试通过，`cargo test --no-fail-fast --locked` 805 通过、0 失败、3 忽略，`web/npm run build` 与 `cargo build --locked` 通过。本机隔离 SQLite 后端设置通告 `127.0.0.1`、绑定 `0.0.0.0`，实际 UDP/TCP socket 均监听 `*:5060`，系统信息分别返回两地址和版本 `2.0.0`。2026-10-18 在本机代理下 `docker compose build gbserver` 成功生成 arm64 镜像；用隔离 PostgreSQL 库和 Redis DB 15 启动容器，健康检查为 healthy，容器内 SIP UDP/TCP 均监听 `0.0.0.0:5060`，同源登录页、静态资源、登录及 HTTP 版本接口正常，OpenAPI 与受保护接口返回 `2.0.0`；容器端口 `18081` 的 Chromium 冒烟 20/20 通过。此次禁用 ZLM 节点并未发布 SIP 宿主端口，设备 LAN 可达性、容器媒体和目标服务器部署仍待验收 |
| M4 回放收流与停止复核 | 回放等待先确认设备 INVITE 200，再等 ZLM 媒体；486 拒绝及无媒体超时按本次 Call-ID 清理。回放媒体 URL 使用 ZLM 实际 `rtp` 应用名，停止核对设备、通道与会话 Call-ID，重复停止返回错误。普通回放、通道回放、下载邀请先登记 ACK 上下文再发包；三处在发包前校验 RTP 端口，发包失败关闭收流端口 | 本机隔离 SQLite + 真实 ZLM + SIP Mock：486 拒绝后无 RTP 残留；200 但无 RTP 时 15 秒超时；正常回放的 FLV 地址可读出 `FLV`，停止后 ZLM 无流且 Mock 收到有效对话内 BYE，错误通道和重复停止被拒绝。通道回放与下载的新增端口检查、真机、目标 Docker 部署仍待运行复验 |
| M4 录像下载结果与落盘 | 下载 INVITE 等设备 SIP 200 和 ZLM RTP 媒体就绪后才调用 `startRecord`；录制启动失败返回业务错误并按本次 Call-ID 发 BYE、关闭 RTP。停止下载先让 ZLM 收尾录制，再对本次 Call-ID 发 BYE，并校验设备和通道；MP4 回调已完成时不回退成 `finalizing` | 本机隔离 SQLite 后端 + 真实 ZLM + SIP Mock：最终代码的 486 拒绝、200 无 RTP 超时与正常推流三场景均通过；无 RTP 约 15 秒报超时并发送有效 BYE；正常停止得到 58,877 字节 MP4、有效 BYE，下载接口 Range 实拉 MP4 文件头，错误通道停止被拒绝；最终后端日志无 `stopRecord` 找不到流。`cargo test --no-fail-fast --locked` 804 通过、0 失败、3 忽略，`cargo build --locked` 通过；`verify_download_runtime.py` 可复跑。真机、目标 Docker 部署仍待验收 |
| M4 点播故障定位与拒绝清理 | 点播时 ZLM 未配置返回业务错误；RTP 开端口失败、设备拒绝及媒体超时均在响应中标出节点地址、流 ID 和请求入口。ZLM HTTP 错误不回显带 Secret 的查询 URL；486 拒绝的 INVITE 不再发送无效 BYE，等待媒体的 Call-ID 与实际 INVITE 一致，失败时按本次会话清理 | 本机隔离 SQLite 后端 + 真实 ZLM + SIP Mock：将 ZLM HTTP 端口指向无监听的 `18081`，点播返回连接错误且无 Secret；Mock 返回 486 时立即失败，ZLM `getRtpInfo` 确认无残留，Mock 未收到 BYE；Mock 回 200 但不发 RTP 时 15 秒超时，RTP 已清理且收到有效对话内 BYE。恢复正常推流后 `verify_play_stop_bye_runtime.py` 通过，停止后 11 秒未重连。定向脱敏测试及全量 Rust 测试通过；真机、目标部署与实际 RTP 端口映射错误仍待验收 |
| M4 RTP 端口范围错误 | 点播在发送 INVITE 前校验 ZLM 分配端口与节点声明的 RTP 范围；端口为 0、范围无效或越界时关闭刚开启的 RTP Server，响应给出节点、流、分配端口与范围 | 本机隔离 SQLite 后端 + 真实 ZLM + SIP Mock：只把隔离库节点范围改为 `40000-40100`，ZLM 分配 `30034`，接口立即拒绝；Mock 未收到 INVITE，`getRtpInfo` 确认无残留。正常范围下 `verify_play_stop_bye_runtime.py` 通过。定向范围测试与全量 Rust 测试通过；实际容器端口映射和目标部署仍待验收 |
| 版本一致性 | SIP `User-Agent` 统一从 Cargo 包版本生成，覆盖设备侧 SIP 和级联请求；HTTP `/api/server/version`、`/api/system/info` 与 OpenAPI 均返回 `2.0.0` | `cargo fmt --check`、Rust 全量测试与 `cargo build --locked` 通过；本机后端启动后对三个 HTTP 出口实测均为 `2.0.0`；级联 REGISTER/INVITE 的 SIP 报文构造测试通过，真机报文待复验 |
| 前端构建 | `web/npm run build` 通过 | Vue 类型检查与 Vite 打包，不代表浏览器播放通过 |
| M1 播放收流 | 普通点播和级联点播在媒体 ready 后不再二次回连。`on_rtp_server_started` 仅表示端口已打开，不误报媒体到达。TCP-PASSIVE 使用 ZLM `tcp_mode=2`、纯主机 `dst_url` 主动连接，并等真实流注册后才返回成功；失败清理 RTP Server 和 Play 会话 | 回归测试覆盖媒体判定、被动模式等待及取消；本机真实 ZLM + SIP Mock：普通模式无 RTP 时 15.0 秒超时、有 RTP 时 FLV 可读；TCP-PASSIVE 无设备媒体时 15.0 秒失败，ZLM RTP Server 0 残留且 Mock 收到 BYE；使用本机 TCP RTP/PS relay 时约 5.73 秒成功、FLV 头为 `FLV`、停止成功。真机仍待复验 |
| M1 录像重试 | 25 次、800ms 的生产预算不变；新增缺流重试和不可恢复错误次数测试 | `start_record_retry_tests` 4/4；本轮 ZLM + SIP Mock 生成新 MP4，详见下行 |
| M1 云录像验收 | `cloudRecord` 用例只接受本轮新建计划后、所选通道新增的非空 MP4 记录，播放与删除复用其 ID；录制等待中检查后端、ZLM 和托管 SIP Mock | Docker Desktop 真实 ZLM + ffmpeg SIP Mock + 临时 SQLite + Chromium：干净目录同步后 3/3 通过；本轮计划 3、流 `34020000001320000001_34020000001320000001`、记录 2、MP4 125446 字节，播放下载和删除均通过；健康检查单测 2/2。真机未覆盖 |
| M4 浏览器媒体与录像 | 新增可显式启用的 WebRTC 真实媒体用例，分别断言 SDP answer、ICE 连通和视频帧解码；FLV 用例结束时主动停止点播 | 本机真实 ZLM + ffmpeg SIP Mock + 临时 SQLite + Chromium：`E2E_REQUIRE_WEBRTC=1 npx playwright test tests/webrtcMedia.spec.ts` 1/1，ICE=`connected`、解码 3 帧、接收 6159 字节；`playUrls`、`cloudRecord`、`deviceControl` 关键用例 5/5，本轮云录像计划 1、新 MP4 记录 1、177512 字节，播放 Range 与删除通过；`web/npm run build` 通过。浏览器证据仍是 Mock 流，真机与生产拓扑待验收 |
| M4 同源静态部署冒烟 | GBServer 直接托管构建后的 `web/dist`，浏览器业务请求和静态资源经同一后端端口；版本出口保持 `2.0.0` | 基线 `6c4344d`、macOS、本机 debug 后端 + 临时 SQLite + ZLM `master/4b07053`（镜像 `sha256:d1c2ee83…`）；无 Vite，`E2E_BASE_URL=http://127.0.0.1:18080 npx playwright test tests/smoke.spec.ts --project=chromium` 20/20（健康、登录、17 个业务页）；`/login` 返回 200 且引用构建静态资源，`/api/server/version`、`/api/system/info`、OpenAPI 都为 `2.0.0`。这是本机同源拓扑冒烟，尚未验证目标服务器 Docker 部署 |
| M4 同源媒体与录像复验 | Playwright 媒体用例通过 `E2E_API_PREFIX=/api` 访问 GBServer，默认仍用 Vite 的 `/dev-api`；浏览器与业务 API 同源，无 Vite | 基线 `7533e13` 的后端 + 本机真实 ZLM + ffmpeg SIP Mock + 临时 SQLite + Chromium：`smoke`/`deviceControl` 21/21；`playUrls` 1/1（FLV 头有效、停止成功），WebRTC 1/1（ICE connected、解码 3 帧、6159 字节），`cloudRecord` 3/3（新计划 1、记录 1、MP4 125651 字节，Range 与删除通过）。曾因 Mock 关闭心跳而被判离线，恢复持续心跳后 WebRTC 通过。仍不是目标服务器 Docker 或真机证据 |
| M4 同源运维与控制复验 | `frontEnd`、`mediaServer`、`operations`、`syCamera` 用例也可选择 `/api`；媒体节点编辑时空 Secret 表示保留现有密钥，切换节点时清空未保存的密钥输入，新增节点仍要求输入 Secret | 本机后端 + ZLM + SIP Mock + 临时 SQLite + Chromium：初次合跑 9/11，媒体节点编辑因列表脱敏但表单强制 Secret 而无法发送保存请求，另 1 项串行跳过；修复后 11/11，媒体节点停用/启用落库，留空编辑后 ZLM 再探测可达；最终密钥输入清空回归 3/3。`web/npm run build` 通过。仅本机 Mock 环境，目标部署待验收 |
| M4 全量浏览器回归 | 直播页验收改为当前的通道点播、播放状态、抓图和停止；停止或切换通道时令旧 WebRTC 协商及播放器回调失效，避免已停止画面被迟到回调改成“播放失败” | 本机 GBServer 同源静态部署 + 真实 ZLM + ffmpeg SIP Mock（持续心跳、每 5 秒上报告警）+ 临时 SQLite：`E2E_BASE_URL=http://127.0.0.1:18080 E2E_API_PREFIX=/api E2E_REQUIRE_WEBRTC=1 E2E_SIP_MOCK_DEVICE_ID=34020000001320000001 npx playwright test --project=chromium` **72/72 通过、0 跳过**（3.2 分钟）；本轮新 MP4 117397 字节，WebRTC ICE connected、解码 3 帧。首轮 5 项失败中，4 项是旧直播 UI 断言和停止时的迟到 WebRTC 状态问题，1 项恰逢 Docker Desktop 重启导致 ZLM 连接中断；稳定环境复跑后均通过。`web/npm run build` 通过。真机与目标服务器仍待验收 |
| M4 Docker 方言构建契约 | 主 Compose 显式传 `postgres`，SQLite Compose 显式传 `sqlite`；Dockerfile 以对应 Cargo 特性构建，并在运行镜像安装健康检查所用的 `curl`；部署手册标明 `2.0.0` 与三方言镜像构建方式 | `docker compose config` 对 PostgreSQL/SQLite 的 build args 与数据库 URL 配对校验通过；本机 `cargo build --no-default-features --features postgres --locked` 通过。2026-10-18 主 Compose 的 PostgreSQL arm64 镜像构建成功，并用隔离 PostgreSQL 库启动验证；SQLite 镜像构建及目标服务器部署仍待验收 |
| M4 容器健康检查 | 运行镜像健康检查改用已安装的 `curl` 请求 `/api/health`，避免依赖未安装的 `wget` | Dockerfile 与 Compose 配置静态核对；2026-10-18 本机 arm64 容器启动后 `docker inspect` 报告 healthy，宿主映射端口 `/api/health` 返回 200；目标服务器部署仍待验收 |
| M4 PostgreSQL 同源运行冒烟 | 使用 PostgreSQL 特性构建的本机后端、隔离 PostgreSQL 数据库、Redis 和真实 ZLM，直接托管 `web/dist`，无 Vite | 隔离库由 `init-postgresql-2.7.4.sql` 初始化；Chromium `smoke.spec.ts` 20/20（健康、登录及业务页面）；管理员诊断 `/api/test/redis` 返回 `connected`，媒体节点列表 1 个在线，版本出口均为 `2.0.0`；测试后停止后端并删除隔离库。这是本机原生后端接容器依赖的拓扑，仍不等于 Docker 后端容器或目标服务器验收 |
| C9 收藏删除 | GET、DELETE 两种方法均进入鉴权，未登录返回 401；登录后 HTTP 对两种删除方法验证了收藏表与 `gb_cloud_record.collect` 一致清除。添加收藏也同时设置两套存储；数字 JSON `id` 可用，添加/删除中途失败均回滚 | SQLite 路由鉴权、登录后往返及两项事务失败注入测试通过；PostgreSQL 16、MySQL 8 初始化隔离库分别完成登录、添加、列表、GET 删除、再次添加、DELETE 数字 JSON 删除，最终两套存储均清空；测试库/容器已清理。当前云录像页面无收藏入口，浏览器页面验收不适用 |
| M2 命令应答路由 | `DeviceControl` 和 `DeviceConfig` 响应已映射；设备、CmdType、SN 不匹配或重复应答不完成 pending；回执携带的错误通道 ID 也被拒绝。命令与查询共用进程内唯一 SN，配置查询 pending 覆盖完整 15 秒等待，发送失败和超时后清理 | 定向测试与全量 Rust 测试通过；SQLite 后端 + SIP Mock 的 `ConfigDownload` 即时返回 `source=live`，延迟 11 秒仍在第 15 秒前收到实时回执（实测 11.01 秒）；真机闭环待验证 |
| M2 不完整回执防护 | 可等待的 `DeviceControl`、`DeviceConfig` 请求要求设备 `<Response>` 同时含有效目标 `DeviceID` 和非空 `Result`；缺字段应答不完成 pending，等待到期保持 `unconfirmed` | 定向测试先复现缺 `DeviceID` 即完成的错误，修复后覆盖两种命令、缺/空目标和缺/空结果，`pending_request` 测试 29/29；`cargo test --no-fail-fast --locked` 791 通过、0 失败、3 个文档测试忽略。本机后端 + SIP Mock 的传输、配置、重启、设防、录像 OK/ERROR/无回执以及重复、迟到场景仍通过；真机异常报文未覆盖 |
| M2 传输模式结果 | 新增进程内唯一 SN、发送失败清理 pending、传输模式 `waitResult=true` 的设备确认/拒绝/未确认状态；设备列表按状态提示 | 本机真实后端 + Python SIP Mock 的接口运行验证：确认、拒绝、仅 SIP 200 无设备回执、重复回执、5.5 秒迟到回执和新旧 SN 隔离均符合预期；其它控制入口和真机回执待做 |
| M2 设防/撤防结果 | 设防接口支持 `waitResult=true`，只接受 `SetGuard`/`ResetGuard`，返回 `sipSent` 与设备确认/拒绝/未确认状态；设备列表提供独立的设防、撤防动作，不再把在线状态当作已设防状态 | Rust 参数校验测试、前端类型检查与构建通过；真实后端 + SIP Mock HTTP/SIP 往返中，设防的确认、拒绝、无设备回执分别返回 `confirmed`、`rejected`、`unconfirmed`，且与传输模式请求 SN 不同。Chromium Playwright 设备列表用例 1/1 通过，覆盖在线/离线按钮及三种提示；真机与其它控制入口仍待验证 |
| M2 远程录像控制结果 | 远程录像命令等待设备执行回执；只有 `Result=OK` 才更新 StateStore 的录像状态并广播 `record_state`。拒绝或无回执的 HTTP 响应 `recording=null`，保留明确的 `deviceResult` | 真实后端 + SIP Mock HTTP/SIP 往返中，确认、拒绝、无回执分别返回 `confirmed`、`rejected`、`unconfirmed`，`StopRecord` 确认后返回 `recording=false`，SN 与其它命令不同；前端构建与全量 Rust 测试 781/781 通过。真机未验证 |
| M2 配置下发 XML | `BasicParam` 的文本值以及自定义 `ConfigType`、`ConfigData` 经过 XML 转义；保留原字段与默认值，避免 `&`、`<` 或带标签的 JSON 破坏 SIP 报文结构 | 两条回归测试先因缺少构造函数失败，修复后通过；`cargo test --no-fail-fast --locked` 789 通过、0 失败、3 个文档测试忽略。未对真实设备下发配置 |
| M2 配置下发结果 | `POST /api/device/config/update` 保持默认即时发送，新增 `waitResult=true` 在 5 秒内等待同设备、SN、`DeviceConfig` 的执行回执；成功响应增加 `sipSent` 和 `deviceResult`，保留原 `result` 字段；错误目标 ID 的配置应答不再完成 pending | 目标 ID 回归测试先失败后通过；本机临时 SQLite 后端 + SIP Mock：默认 `sent`，等待后的 OK=`confirmed`、ERROR=`rejected`、仅 SIP 200=`unconfirmed`，另覆盖重复及 5.5 秒迟到回执；`cargo test --no-fail-fast --locked` 790 通过、0 失败、3 个文档测试忽略。真机配置下发未验证 |
| M2 远程重启结果 | `GET /api/device/control/reboot` 保持默认即时返回，新增 `waitResult=true` 等待同设备、SN 的 `DeviceControl` 执行回执；响应增加 `sipSent`、`deviceResult`，保留原 `result` 字段 | 本机临时 SQLite 后端 + SIP Mock：测试先复现缺少结果字段；修复后默认 `sent`，等待后的 OK=`confirmed`、ERROR=`rejected`、仅 SIP 200=`unconfirmed`，重复及 5.5 秒迟到回执场景通过。真机重启未验证 |
| M2 预置位结果 | `GET /api/device/control/preset` 要求通道 ID、合法预置位动作和 1–255 编号，拒绝把未知动作兜底成 STOP；默认即时返回 `sent`，`waitResult=true` 等待同设备、通道、SN 的执行回执，保留原 `result` 字段 | 参数校验测试先复现缺通道仍进入发送路径，修复后通过；本机后端 + SIP Mock 对预置位确认、拒绝、仅 SIP 200、默认即时返回均通过；`cargo test --no-fail-fast --locked` 792 通过、0 失败、3 个文档测试忽略。真机预置位未验证 |
| M2 PTZ 与中亿视图预置位 | `/api/device/control/ptz` 在发送前校验动作和预置位编号；未知动作不再兜底成 STOP，`/api/sy/camera/control/ptz` 传入的预置位编号正确进入 PTZ XML；即时响应标明 SIP 已发送和设备结果仍为 `sent` | 参数回归测试先失败后通过；本机后端 + SIP Mock 实测中亿视图 `GOTO_PRESET&preset=3` 发出 `PTZCmd=A50F01820003003A`，控制回执完整场景通过；全量 Rust 测试 793 通过、0 失败、3 个文档测试忽略。真机 PTZ 未验证 |
| M2 PTZ 执行结果 | `/api/device/control/ptz` 保持默认即时 `sent`，新增 `waitResult=true`：发送前登记同设备、通道、SN 的 `DeviceControl` 待回执请求，5 秒内区分 `confirmed`、`rejected`、`unconfirmed`，拒绝日志包含设备、通道、SN、结果码 | 本机隔离 SQLite 后端 + SIP Mock：测试先复现 `Result=OK` 仍返回 `sent`；修复后以不同的设备/通道目标验证即时发送、OK、ERROR、仅 SIP 200 无回执，以及 5.5 秒迟到回执与新旧 SN 隔离均通过；拒绝日志含 `result_code=ERROR`。`cargo test --no-fail-fast --locked` 807 通过、0 失败、3 忽略；真机 PTZ 待复验 |
| M2 前端兼容控制响应语义 | `/api/front-end/*` 的云台、镜头、预置位、巡航、扫描和辅助控制仍即时下发；共同响应增加 `sipSent=true`、`deviceResult.status=sent`，14 处原称“操作成功”的文案改为“命令已发送”，OpenAPI 示例同步 | 响应契约单测先复现缺少 `data.sipSent`，修复后通过；隔离 SQLite 后端 + SIP Mock + Chromium `frontEnd.spec.ts` 3/3，通过 PTZ 与预置位的实际 HTTP 响应验证“已发送”及状态字段；全量 Rust 测试 808 通过、0 失败、3 忽略。此处不等待设备执行回执，真机仍待验收 |
| M2 通用通道 PTZ 参数 | `/api/common/channel/front-end/ptz` 仅接受已定义的 PTZ 动作，拒绝负数及超过 255 的速度；STOP 仍允许速度 0。无效参数在查库与发送 SIP 前返回错误，不会被兜底为 STOP 或截断成 `u8` | 参数定向测试及全量 Rust 测试 794 通过、0 失败、3 个文档测试忽略；尚未在真机验证该兼容入口 |
| M2 通用通道镜头与预置位 | 聚焦、光圈仅接受明确开关动作和 1–255 速度，实际编码使用请求速度；预置位设置、调用、删除要求 1–255 编号，响应只声明命令已发送，避免将未收到设备回执写成操作成功 | 指令字节和参数定向测试通过；全量 Rust 测试 796 通过、0 失败、3 个文档测试忽略。本机后端 + SIP Mock 先同步目录再用通道数据库 ID 发聚焦速度 40、调用预置位 3，Mock 分别收到 `A50F01422800001F`、`A50F01820003003A`；编号 256 被拒绝，既有控制回执正反场景全部通过。通用通道兼容入口尚未在真机验证 |
| M4 Catalog 多包同步 | 同步按 `SumNum` 声明的目录条目总数和唯一通道 ID 收齐，重复/乱序包不提前完成；收包数与目录条目数分开返回，未知总包数显示 `null`；旧 SN 响应不推进新会话或覆盖通道 | 定向测试先复现按包数统计导致 3 条目录在 2 包后不完成，修复后通过；本机后端 + SIP Mock 17 通道分 3 包，HTTP 返回 `done`、17/17 条目、3 包、无错误，原有控制回执场景同时通过。真实设备的分页/乱序/迟到报文仍待复验 |
| M4 心跳超时与恢复 | 隔离后端设 `GBSERVER__SIP__KEEPALIVE_TIMEOUT=3`、`GBSERVER__SIP__HEARTBEAT__TIMEOUT_MULTIPLIER=1`、`GBSERVER__SIP__HEARTBEAT__CHECK_INTERVAL_SECS=1`；无自动心跳的 SIP Mock 注册后超时置离线，离线控制请求拒绝，重新注册恢复在线 | `mock/tools/sip-device/verify_heartbeat_timeout_runtime.py` 对本机后端 + 临时 SQLite 实际运行通过：在线 → 超时离线 → PTZ 拒绝 → 重注册在线。仅是 Mock 与缩短的超时配置；真实设备及生产默认心跳时序待验证 |
| M4 主动停止点播 | `/api/play/stop` 在无活动会话或 BYE 发送失败时返回业务错误；主动停止会清理重连登记并短暂抑制旧播放器、缩略图的缺流 Hook，显式重新点播立即解除抑制；已终止会话不接受迟到响应或状态更新重新激活 | 本机真实 ZLM + SIP Mock：无会话停止返回错误，正常点播停止收到有效对话内 BYE；等待 11 秒覆盖缩略图重试窗口后再次停止返回无活动会话，未发第二次 BYE。`verify_play_stop_bye_runtime.py` 通过；仍需真机和目标部署复验 |
| C8 直播音频标志 | 点播响应优先以当前 ZLM 流的 ready 音频 track 判定 `hasAudio`，无 track 时回退目录字段，并以 `audioSource` 标明来源 | 音频 track 单测、前端构建及 `cargo test --no-fail-fast --locked`（774 通过、3 文档测试忽略）通过；本轮 ZLM + Mock 点播返回 `audioSource=media` 且 `hasAudio=true`，ZLM 同流 ready 音频 track；真机待复验 |
| M4 多方言运行 | PostgreSQL 与 MySQL 特性分别 `cargo build --no-default-features --features <dialect> --locked` 通过；独立测试库按对应初始化 SQL 建表，后端启动、登录、媒体节点/设备列表查询、收藏 GET 和 DELETE 往返均通过 | PostgreSQL 16 容器的隔离库与 MySQL 8 独立临时容器；各 31 张初始化表，测试后隔离库/容器已清理。证明本轮相关路径可运行，不等于全部业务及目标部署验收 |
| M4 平台通道跨方言更新 | MySQL 自定义名称/地址更新缺少 `UPDATE ... SET`，隔离库测试先复现 1064 错误，修复后通过；PostgreSQL 改用参数绑定；SQLite 共享分支的往返测试通过 | MySQL 8 与 PostgreSQL 16 初始化隔离库分别运行 `mysql_platform_channel`、`postgres_platform_channel` 的忽略测试；两列同时/分别更新及含单引号值通过。默认 SQLite 全量测试包含 `sqlite_custom_fields_roundtrip` |
| M3 管理员诊断 | `on_play`/`on_publish` 各保留最近一条白名单元数据；管理员可查 Hook 和 Redis/StateStore 状态。媒体节点列表和检测响应不返回保存的 ZLM secret；ZLM 代理要求管理员并拒绝原始配置读取，配置下发失败摘要不回显配置值 | 定向诊断及媒体节点测试通过，完整 `cargo test --no-fail-fast --locked` 777 通过、3 文档测试忽略；本机真实 Redis 容器停止时返回 `ping_failed`，恢复后 `connected`；真实 ZLM 容器停止时节点检测返回脱敏错误，恢复后 `reachable=true`。代理 GET 当前返回 405，POST 权限和配置拦截已有回归测试 |

本轮尚未接入真实 GB28181 设备；ZLM + Mock 及本机三方言的证据不能替代真机与目标部署拓扑验收。

> 📌 **最近更新：2026-09-19（真实设备接入核验轮，HEAD `8ecec6a`）**
> 本轮把第一台**真实国标设备**（EasyGBD，`34020000001320128497`，TCP）接进平台并做了端到端实测，
> 同时把 §1 的全部计数、§2 的能力矩阵、§6 的验证证据按当前代码/运行态重新实测。
> 逐轮修复过程记录（阶段性快照、修复叙述）已按「只保留最新状态」的要求清理，需要时走 git 历史。
>
> **补充（同日）**：项目转入**独立演进**，全仓清除外部实现（WVP / LiveGBS 等）的命名与引用，
> 并完成响应信封类型、收藏表名等实体改名（详见 §3 首条）。
>
> 本文档与 [`OPEN_ISSUES.md`](OPEN_ISSUES.md) 的分工：
> **本文档 = 已实现什么、为什么这么设计、已验证过什么**；**OPEN_ISSUES = 还没做什么**。

## 1. 规模基线（2026-09-19 实测 @ `8ecec6a`）

| 维度 | 数值 | 复现命令 |
|------|------|----------|
| 后端代码量 | 87,662 行 Rust | `find src -name '*.rs' \| xargs wc -l` |
| 已注册路由 | 430 条唯一 `/api/...` 路径（`router.rs` 425 处 `.route(`） | `grep -oE '"/api/[^"]*"' src/router.rs \| sort -u \| wc -l` |
| Handler 模块 | 31 个（`stub.rs` / `device_stub.rs` **是真实实现**，非兼容 shim，见 §3） | `grep -c 'pub mod' src/handlers/mod.rs` |
| 后端测试 | **750 通过 / 0 失败 / 3 忽略**（15 个测试二进制） | `cargo test --no-fail-fast` |
| 编译 | `cargo check` 0 error；clippy 272 条告警（2026-09-19 早测，本轮未重测） | `cargo check` / `cargo clippy --all-targets` |
| 前端 | 18 个业务视图目录（另有 `404.vue` / `redirect.vue` 两个顶层文件）、17 个 API 模块、13 个通用组件、42 个 SVG 图标、***174*** 处 `url:` 字面量 | `find web/src/views -mindepth 1 -maxdepth 1 -type d \| wc -l`；`grep -oE "url[[:space:]]*:[[:space:]]*[\`'\"]" web/src/api/*.ts \| wc -l` |
| e2e | 17 个 spec（59 条 `test()` / 9 条 `test.describe()`）；最近一次运行 ***35 通过 / 0 失败 / 0 跳过*** | `ls e2e/tests/*.spec.ts \| wc -l`；`e2e/test-results/.last-run.json` |
| 旧 Vue 2 前端 | 已于 2026-09-19 删除，仅存 git 历史 | `git log --oneline -- web-legacy-vue2` |

## 2. 已实现能力矩阵

> 这是 2026-09-19 的快照，只按时补记明显过时的格子；此后每一轮的变化见文首的带日期条目。
> 2026-12-02 补记：API Key 已有管理界面（2026-10-20 起，`/#/apiKey`）；SY 定制端点
> 2026-09-19 之后补齐为 23 条；对讲面板 2026-12-02 起挂在「通道播放」对话框里；分享
> 2026-12-02 起有落地页 `/#/share`；录像计划的定时截图 2026-12-02 起生效。

「真机」列 = 该模块**是否已被真实设备（EasyGBD `34020000001320128497`）实测覆盖**；
`—` 表示尚未用真机验证（不等于不可用）。注意 `stub.rs` / `device_stub.rs` 承载的条目
是**真实实现**（见 §3）。

| 模块 | 状态 | 真机 | 说明 |
|------|------|------|------|
| 用户 / 认证 | ✅ 完整 | — | JWT（`access-token` / `Authorization: Bearer`）+ API Key（`X-API-Key` / `apiKey`），审计日志异步落库 |
| API Key | ✅ 完整 | — | add / delete / enable / disable / remark / reset / list；管理界面 `/#/apiKey`（2026-10-20 起） |
| 角色 | ✅ 完整 | — | all / add / delete |
| 设备 CRUD / 接入 | ✅ 完整 | ✅ | 含统计、tree、status、channels；真机：401 摘要鉴权注册、DeviceInfo、Keepalive、目录同步、注销+重注册、传输模式切换 |
| 设备控制 | ✅ 完整 | ⚠️ 部分 | PTZ / 预置位 / 布防 / 录像 / 重启 / 批量；含扫描、巡航、雨刷、光圈、聚焦、拉框缩放。真机仅测了传输模式切换（设备回 `Result=OK`，但***平台未解析 DeviceControl 应答***，见 B14） |
| 设备配置查询 / 更新 | ✅ 完整 | — | 走 SIP 并***等待设备响应***（15s 超时，`handlers/device_control.rs:339`、`device_stub.rs:417`），非 fire-and-forget |
| 通道 | ✅ 完整 | ✅ | 含 civilCode、parent、地图瓦片、行业编码、网络标识；真机目录 1 通道入库（单包，未覆盖分页/乱序） |
| 直播 | ✅ 完整 | ✅ | start / stop / snap / ssrc / share / broadcast / webrtc。真机点播+FLV 实拉成功（见 §6） |
| 回放 | ✅ 完整 | — | start / stop / pause / resume / seek / speed |
| 云端录像 | ✅ 完整 | — | 计划 → 录制 → 落库 → 播放 → 删除全链路 |
| 推流 / 拉流代理 | ✅ 完整 | — | push + proxy + ffmpeg_cmd 启停 |
| 上级平台（级联） | ✅ 完整 | — | REGISTER 保活、目录/通道同步、级联推流、上级点播本级 |
| 媒体节点（ZLM） | ✅ 完整 | — | list / one / save / online / check / load / media_info / record_check；多节点最少负载选择 |
| 录像计划 | ✅ 完整 | — | 分钟 / ISO 星期口径、到点自动拉流录制 |
| 区域 / 业务分组 | ✅ 完整 | — | tree / path / addByCivilCode / sync；前端界面已补 |
| 日志 | ✅ 完整 | — | 列表 + 文件下载（三方言均可用） |
| 报警 | ✅ 完整 | — | list / before / detail / clear / handle / snap / device / batch / delete |
| 对讲 | ✅ 完整 | — | invite / start / stop / ack / bye / status / list；音频上行端到端验证过（假设备） |
| 语音广播 | ✅ 完整 | — | start / stop |
| RTP / PS | ✅ 完整 | — | send / receive + getTestPort |
| 移动位置 | ✅ 完整 | — | 订阅 + history 查询，打通两张位置表 |
| WebRTC | ✅ 可用 | ⚠️ | 直播页与通道播放对话框均已接入；GB28181 流已由用户在当前部署环境验证可正常播放。不同设备及网络拓扑仍建议在交付验收时覆盖。 |
| JT1078 车载终端 | ✅ 路由齐全 | — | 终端 / 通道 / 围栏（圆/多边形/矩形）/ 路线 / 位置 / 多媒体检索 / 录像下载；***GBServer 独有扩展***；真终端未测（D2） |
| 中亿视图（SY） | ✅ 完整 | — | `/api/sy/*` 共 23 条（原 13 条 + 2026-09-19 之后按「复用已有实现、只加前缀别名」补齐的 10 条）；对接方的字段级契约仍未取得（A1） |
| 系统 / 监控 | ✅ 完整 | — | `/api/system/info`、`/api/server/system/info`、`/metrics`（12 个指标族）、`/api/health`、`/api/ready` |

## 3. 关键设计决策

保留这些结论是为了避免后人重复论证同一个问题。

- **接口文档：代码优先的 OpenAPI（2026-09-19 新增）**。全部 **416** 条路由都由
  handler 上的 `#[utoipa::path]` 注解驱动：`routes!()` 一次注册同时产出 axum 路由与
  OpenAPI path，**结构上不可能「加了路由忘写文档」**。`/swagger-ui` 交互式文档（右上角
  Authorize 填 JWT / API Key 即可直接调用），`/api/openapi.json` 出 OpenAPI 3.1 规范。
  实现与运维见 [`OPENAPI_GUIDE.md`](OPENAPI_GUIDE.md)。
  - 受保护路由（403 条）挂 `auth_middleware` + 审计；公开路由（13 条：登录、health、
    ready、metrics、ZLM hook、RPC、分享播放、缩略图、WebSocket、对讲音频）不挂鉴权。
  - 覆盖门禁：`test_every_documented_path_is_routable` 遍历 spec 每条路径真实发请求并
    断言非 404 —— 文档与实现漂移、迁移丢路由都会在 CI 暴露。
  - 为此把 axum 从 0.7.9 升到 0.8.9（`utoipa-axum` 要求），84 条路由的路径参数
    语法 `:param` → `{param}`；`tower 0.5` / `tower-http 0.6`（http 1.x）。
- **项目自 2026-09-19 起独立演进，不再保留任何外部实现（WVP / LiveGBS 等）的命名与引用**。
  已完成的实体改名（**API 契约不变**，只是内部命名）：
  - 响应信封类型改名为 `ApiResult<T>`（`src/response.rs`，888 处调用点、前端
    `web/src/types/api.ts` 的 `ApiResult<T>`）；JSON 形状仍是 `{code,msg,data}`。
  - 设备配置查询/下发 handler 改为 `config_query_*` / `config_set_*`，DTO 改为
    `ConfigQueryParams`；告警批量删除改为 `alarm_delete_batch`。路由路径未变。
  - 收藏录像表改名为 `gb_record_collect`。**不做旧表兼容迁移**：全仓已无旧表名字面量，
    老部署升级后收藏列表为空（收藏无对外契约承诺）；需要保留数据时手工执行
    `ALTER TABLE <旧表名> RENAME TO gb_record_collect`。
  - Redis 录制态键只认 `gbserver:recording:*`，不再回退读旧命名空间（在途录制态丢失可由
    设备重新上报恢复）。
  - 全仓（代码 / 注释 / 文档 / 测试名）已无任何 WVP / LiveGBS 残留。
- **管理员判定集中在 `src/handlers/authz.rs`**（2026-09-19 新增）：`authority == "0"`
  为管理员、内置角色 `id = 1` 兜底，拒绝返回 `ErrorCode::Error403`。此前 `require_admin`
  内联在 `handlers/user.rs`、硬编码 `role_id == 1`，且只覆盖 4 个端点 —— 导致
  `/api/role/*`、`/api/userApiKey/*`、`/api/user/{users,all}` 任何已登录用户都能调，
  普通用户可自助创建管理员级角色。当前 `authz::require_admin` 有 **17 处调用**
  （`role.rs` 3 / `user.rs` 7 / `stub.rs` 7）。**新增管理类端点必须调用 `authz::require_admin`。**
- **用户列表查询用 `LEFT JOIN` 角色表**：`gb_user` 与 `gb_user_role` 之间没有外键约束，
  历史上删角色不校验引用会留下悬空 `role_id`；用 `INNER JOIN` 时这些用户会被 SQL
  静默丢出列表，而 `count_users` 仍计入 —— 表现为「共 N 条只有 N-k 行、翻页也找不回」。
- **`stub.rs` / `device_stub.rs` 是生产实现，不是待退役的兼容层**（2026-09-19 复核更正）：
  这两个文件名为 `stub`，但 64 个 entry **全部是真实实现**（落库 / 下发 SIP / 调 ZLM），
  没有空占位。其中 **48 条是当前 Vue 3 前端正在调用的活跃路径**。它们的自我描述
  「真实实现已迁出、仅挂旧路径」与实际不符 —— 实现从未迁出，函数体就在文件内。
  详见 [`STUB_COMPAT_PLAN.md`](STUB_COMPAT_PLAN.md)。
- **JT1078 是本项目的独有扩展**：国标协议栈之外自行实现的车辆终端协议层；
  协议操作层 12 个端点均为真实下发并等待终端通用应答，已无「已受理」占位响应。
- **状态源统一到 `StateStore`**：`src/cache.rs` 与 `src/sip/gb28181/cascade_service.rs`
  已确认零生产调用并整体删除（后者 751 行）；级联代码现位于 `src/cascade/`、
  `src/sip/gb28181/cascade.rs`、`src/sip/gb28181/cascade_forward.rs`。
  负载均衡回退链为 `StateStore → ZLM 实时计数 → 首个节点`。
- **数据库三方言用一份 SQL 文本**：统一走 `db::dialect::dialect_sql()` 改写占位符，
  避免「改了这里忘了那里」。注意事项见 [`DB_DIALECT_NOTES.md`](DB_DIALECT_NOTES.md)。
- **三个驱动同时编进同一个二进制，运行期按 `database.url` 的 scheme 选库**
  （2026-10-25 改造）：`Cargo.toml` 的 `default = ["sqlite", "mysql", "postgres"]`
  三个 feature **必须同时开**（少开直接 `compile_error!`）—— 改造前是「编译期互斥三选一」，
  每次换库要重新编译；现在换库只改配置文件里的 `database.url`。
  方案与选型证据见 [`DB_RUNTIME_DIALECT_PLAN.md`](DB_RUNTIME_DIALECT_PLAN.md)。
- **CI 自动触发保持关闭**：按用户要求只保留 `workflow_dispatch` 手动触发
  （`.github/workflows/ci.yml`），GitHub 层面也已 disable。
- **SIP 的 UDP/TCP 共用同一端口**（默认 5060）：国标设备用「同一端口 + 传输方式」
  接入，`sip.tcp_port` 默认等于 `sip.port`。**别再把它写成 5061** —— 那是旧文档
  遗留的错误值，照抄会让 TCP 设备注册不上。

## 4. 真实设备接入核验（2026-09-19，第一台真机）

| 项 | 值 |
|----|----|
| GB-ID | `34020000001320128497` |
| 名称 / 厂商 / 型号 / 固件 | EasyGBD-128497 / easygbd / `34020000001320128497` / V2.0 |
| 传输 | TCP，注册后由平台切到 `TCP-PASSIVE` |
| 地址 | 192.168.3.121:15060 |
| 通道 | 1 个（`34020000001310000001`，真机流为 **H264 1080×1920@26fps + G.711A(PCMA)**） |

**已核验通过**（逐条证据见 §6）：401 摘要注册与续期、注销（expires=0）后重注册、
Keepalive（30s）、注册后自动 DeviceInfo 查询并落库、目录同步、平台→设备延迟探针（200 OK）、
传输模式切换下发（设备回 `Result=OK`）、实时点播 + FLV 实拉 + 通道缩略图落盘、停止点播。

**真机上暴露、已登记为待办的问题**（详见 OPEN_ISSUES）：
B1（设备 200 OK 宣告的端口 ≠ ZLM RTP 端口时 `connectRtpServer` 被 ZLM 拒绝）、
B6（`play_stop` 把 BYE 发给了**已终止的旧会话**）、
B14（设备 `DeviceControl` 应答未被解析）、
C8（通道 `hasAudio` 与实际流不符：流里有 G.711A，接口却报 `hasAudio=false`）。

**真机尚未覆盖**：PTZ / 布防 / 录像 / 重启 / 配置查询、回放与下载、对讲与语音广播、
目录分页（本机 `SumNum=1` 单包）、设备主动 BYE、心跳超时下线、JT1078 真终端。

## 5. 前端 ↔ 后端契约审计结论

2026-09-12 对 **16 个 API 模块 / 130 条契约**做了逐条审计（前端 `web/src/api/` 的调用
形态与本仓库 router / DTO / 响应键名逐字段比对），逐模块结论如下。审计原文已归档至 git 历史。

| 模块 | 条目 | 结论 |
|------|------|------|
| `channel.ts` | 8 | ✅ 已修 |
| `alarm.ts` | 10 | ✅ 已修 |
| `live.ts` | 6 | ✅ 已修 |
| `user.ts` | 6 | ✅ 已修（`query` 搜索 / 权限缺口 / 悬空角色，见 OPEN_ISSUES C5–C7） |
| `cloudRecord.ts` | 14 | ✅ 已修（连带修掉 5 个审计未覆盖的深层缺陷） |
| `device.ts` | 6 | ✅ 已修 |
| `jtDevice.ts` | 13 | ✅ 已修（连带修掉 TEXT 列声明成 `Option<i32>` 的 500） |
| `log.ts` | 7 | ✅ 已修（postgres `serial` vs `i64` 的 500） |
| `mediaServer.ts` | 7 | ✅ 已修（连带修掉心跳时间戳格式导致的「节点全部误判离线」） |
| `platform.ts` | 11 | ✅ 已修（`serverGBDomain` 曾错填成 `sip.realm`） |
| `playback.ts` | 3 | ✅ 已修 |
| `region.ts` | 8 | ✅ 已修（并补上整个模块缺失的前端界面） |
| `streamProxy.ts` | 10 | ✅ 已修 |
| `streamPush.ts` | 12 | ✅ 已修 |
| `syCamera.ts` | 6 | ✅ 已修 |
| `talk.ts` | 1 | ✅ 已修 |

## 6. 已验证过什么（证据类型）

说明这些能力**有实测证据**，不是「路由挂载即认为可用」：

- **真机闭环（2026-09-19，第一台真实国标设备）**：
  - 注册链路：`REGISTER → 401 Challenge → 200`（expires 3600）、注销（expires=0）后 25s 内重注册；
  - 注册后**自动 DeviceInfo 查询**并落库（name/manufacturer/model/firmware 均有值）；
  - 目录同步：`SumNum=1`、1 包、1 通道入库；
  - 延迟探针：每 15s 一条 MESSAGE，设备回 200 OK 结算 RTT；
  - 实时点播：`INVITE → 100 → 200 OK → ACK`，ZLM 出流后**FLV 实拉 3,291,903 字节 / 6s**，
    `ffprobe` 识别为 **H264 1080×1920 + pcm_alaw**；缩略图落盘
    `data/snapshots/34020000001320128497_34020000001310000001.jpg`（98,327 字节）；
  - 停止点播：ZLM 资源与流列表均清空。
- **核心闭环（模拟设备 + 真实 ZLM）**：历史回放 + 回放控制、回放进程被杀后的重启恢复
  （2026-11-24）、对讲（假设备收到 RTP 包）、语音广播、设备控制 5 项、JT1078 终端/通道、
  级联平台、云录像全链路。
- **三方言运行时验证**：PostgreSQL 与 MySQL 都真机跑过全量冒烟，抓到并修掉
  数十处只在非 SQLite 上炸的缺陷（占位符语法、列类型、`INSERT ... RETURNING`、
  `CAST` 等）。
- **真实 ZLM 集成**：hook 全链路、流列表、录制文件落盘/删除、多节点负载均衡。
- **测试基线（2026-09-19 实测）**：`cargo test --no-fail-fast` **750 通过 / 0 失败 / 3 忽略**。
- **e2e 体系**：Playwright 17 个 spec / 59 条 `test()`，覆盖设备/通道/直播/回放/云录像/
  推流/代理/平台/区域/媒体节点/终端/日志/报警/控制台等页面；最近一次运行
  **35 通过 / 0 失败**（`e2e/test-results/.last-run.json` 为 `status: passed`）。

> ⚠️ e2e 最近一次运行是**筛选后的 35 条**，不是 59 条全量；**三方言冒烟与全量 e2e
> 在本轮未重跑**。上表中非真机部分为历史验证结论。

## 7. 相关文档

| 文档 | 用途 |
|------|------|
| [`ROADMAP_2.0.md`](ROADMAP_2.0.md) | 2.0.0 迭代顺序、范围与验收条件 |
| [`OPEN_ISSUES.md`](OPEN_ISSUES.md) | **未完成 / 未验证事项**（唯一待办表） |
| [`DEPLOYMENT_GUIDE.md`](DEPLOYMENT_GUIDE.md) | 构建、运行、部署分级、配置、监控、灾备、升级 |
| [`DB_DIALECT_NOTES.md`](DB_DIALECT_NOTES.md) | 写多方言 SQL 的注意事项 |
| [`DB_RUNTIME_DIALECT_PLAN.md`](DB_RUNTIME_DIALECT_PLAN.md) | 运行期多方言方案：选型证据（为何否决 `Any` 驱动）、四个分发宏的语义边界、事务方案、验收要求、转换工具链 |
| [`STUB_COMPAT_PLAN.md`](STUB_COMPAT_PLAN.md) | `stub.rs` / `device_stub.rs` 的真实定位与清退评估（当前不建议清退） |
| [`../web/README.md`](../web/README.md) | 前端说明 |
| [`../e2e/README.md`](../e2e/README.md) | 端到端测试说明 |
| [`../mock/README.md`](../mock/README.md) | 模拟测试资源 |
