# SIP Device Mock

模拟 GB/T 28181-2016 国标设备（NVR / IPC / 平台下级）的 Python 工具。

## 启动

```bash
# 默认：连接到本地 GBServer SIP 端口
python3 sip_device_mock.py

# 自定义参数
python3 sip_device_mock.py \
  --server 127.0.0.1:5060 \
  --device-id 34020000001320000001 \
  --username admin \
  --password admin123 \
  --channels 32 \
  --auto-register \
  --auto-keepalive 30
```

## 行为验证

启动后到 `mock/logs/` 查看日志（通过 `start-mocks.sh` 启动时自动记录）。预期：

```
[INFO] sip-device-mock: SIP mock listening on 0.0.0.0:15060
[INFO] sip-device-mock: REGISTER sent (cseq=1)
[INFO] sip-device-mock: RX <- 127.0.0.1:5060: SIP/2.0 401 Unauthorized
[INFO] sip-device-mock: REGISTER (with Digest) sent (cseq=2)
[INFO] sip-device-mock: 200 OK for REGISTER
[INFO] sip-device-mock: 设备已注册到 ('127.0.0.1', 5060)
[INFO] sip-device-mock: Keepalive #1 sent
```

## 端到端场景

```bash
# 1. 启动后端
cd /Users/letmlook/code/GBServer && cargo run

# 2. 启动 SIP mock
python3 sip_device_mock.py --auto-register

# 3. 触发目录查询（通过 GBServer HTTP API）
curl -X POST http://127.0.0.1:18080/api/device/query/subscribe/catalog \
  -H "Content-Type: application/json" \
  -H "access-token: <jwt>" \
  -d '{"deviceId":"34020000001320000001"}'

# 4. 看 mock 端日志：会显示 Catalog 请求到达、响应按 8 个一分包
```

## 支持的消息

| 方向 | 消息 | 实现 |
|------|------|------|
| 上行 | REGISTER（含 Digest 重试） | ✅ |
| 上行 | 周期性 Keepalive (MESSAGE / Notify) | ✅ |
| 上行 | UNREGISTER（Expires: 0） | ✅ |
| 下行 | SUBSCRIBE | ✅ 应答 200 OK |
| 下行 | MESSAGE Catalog | ✅ 多包聚合响应 |
| 下行 | MESSAGE DeviceInfo | ✅ 响应 |
| 下行 | MESSAGE DeviceStatus | ✅ 响应 |
| 下行 | MESSAGE DeviceControl | ✅ 先回 SIP 200，再按参数发设备层 `<Response><Result>`；可模拟拒绝、缺失、迟到与重复 |
| 下行 | INVITE 实时 | ✅ 默认 200 OK + SDP + 3 秒后 BYE；`--invite-status 486/503` 可模拟设备拒绝 |
| 下行 | INFO（MANSRTSP PTZ） | ✅ 200 OK |

## 参数列表

| 参数 | 默认 | 说明 |
|------|------|------|
| `--server` | `127.0.0.1:5060` | GBServer SIP 地址 |
| `--local-port` | 15060 | 本地 UDP 端口 |
| `--device-id` | `34020000001320000001` | 20 位设备 ID |
| `--device-name` | `MockCamera-01` | 设备名 |
| `--manufacturer` | `MockVendor` | 厂商 |
| `--model` | `MOCK-IPC-100` | 型号 |
| `--firmware` | `1.0.0-mock` | 固件版本 |
| `--channels` | 4 | 通道数（Catalog 多包测试用） |
| `--invite-status` | 200 | `486` 或 `503` 时拒绝 INVITE，不建立会话或发送媒体 |
| `--username` | `admin` | Digest 用户名 |
| `--password` | `admin123` | Digest 密码（**需与 config/[sip] password 一致**） |
| `--realm` | 从 device-id 推断 | SIP 域 |
| `--expires` | 3600 | 注册有效期（秒） |
| `--auto-register` | `true` | 启动后自动注册 |
| `--no-auto-register` | - | 禁用自动注册 |
| `--auto-keepalive` | 30 | 心跳间隔（秒），0 表示不发送 |
| `--control-result` | `ok` | `ok` / `reject` / `silent`；`silent` 仍回 SIP 200 |
| `--control-result-delay-ms` | 0 | 设备层回执延迟；大于 5000 可模拟平台等待超时 |
| `--control-result-repeats` | 1 | 同一回执发送次数（1–3） |
| `--config-result-delay-ms` | 0 | `ConfigDownload` 回执延迟；11000 可验证平台 15 秒等待窗跨过 10 秒清理周期 |

传输模式结果运行验收：在隔离的 SQLite 后端启动后，执行
`python3 mock/tools/sip-device/verify_control_result_runtime.py`。脚本短暂占用本机
UDP 15060，依次验证确认、拒绝、无回执、重复、迟到及 SN 隔离；它不会启动后端。
可用 `GBSERVER_TEST_URL`、`GBSERVER_TEST_USERNAME`、`GBSERVER_TEST_PASSWORD`、
`GBSERVER_TEST_DEVICE_ID`、`GBSERVER_TEST_SIP_PASSWORD` 覆盖测试环境参数。

### 故障与编排接口

这几个参数配合 `--send-rtp`（用 ffmpeg 合成 H264/PS 推给平台）使用，供 `verify_*_runtime.py`
在真实 ZLMediaKit 面前编排异常时序。这些脚本自己起临时的后端与 ZLM 容器，不碰已有部署；
`target/debug/gbserver` 需要事先构建。

| 参数 | 说明 |
|------|------|
| `--auto-bye-secs 0` | 不自动挂断，由平台或脚本决定何时结束对话 |
| `--keep-rtp-after-bye` | 收到 BYE 照常回 200 OK，但继续推流：模拟不认 BYE 的设备 |
| `--rtp-stop-file <文件>` | 这个文件出现时停止推 RTP，对话与注册不变：模拟设备侧断流 |
| `--rx-journal <文件>` | 把收到的每条 SIP 报文追加到文件（每条以 `<<< 毫秒` 起头），供脚本核对平台的应答 |
| `--sip-command-dir <目录>` | 目录里出现的 `*.sip` 文件按文件名顺序原样发给平台，发完改名 `.sent`：脚本借此替设备发信令 |

`verify_inbound_cancel_runtime.py` 用后两个参数让设备主动 INVITE 平台再 CANCEL 它，
核对平台对 CANCEL 的应答（200 加 487、迟到的 481、抄走平台对话标识的 CANCEL、重传），
以及没在平台登记过的来电方 INVITE 只回 403、ZLM 上不开收流端口。
`verify_cleanup_retry_runtime.py` 用 `--keep-rtp-after-bye` 核对没关掉的收流端口会被重试。
`verify_cascade_pull_runtime.py` 替上级平台发点播本级通道的 INVITE，并在后端到 ZLM 的 HTTP 请求
前挡一个只拖慢 `openRtpServer` 的代理：等发送端口期间的 CANCEL 得到 200 加 487，端口被收回，
平台不去 INVITE 设备；没有 CANCEL 的 INVITE 正常回 200，应答之后的 CANCEL 只回 481，上级的
BYE 收回端口。

## 故障排查

- **注册死循环 401**：检查 `config/application.toml` `[sip] password` 与 `--password` 一致
- **GBServer 收不到设备**：检查 SIP mock 日志是否成功收到 200 OK
- **Catalog 收不到**：mock 端会每 8 个通道回一包，确认设备配置 `--channels` ≥ 1
