import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'

/** /api/play/start 的实际返回（后端 play.rs 一次给出全部可用地址）。 */
export interface PlayStartResult {
  app: string
  stream: string
  streamId?: string
  playUrl: string
  flvUrl?: string
  wsUrl?: string
  ws_flv?: string
  hls?: string
  webrtc?: string
  deviceId?: string
  channelId?: string
  hasAudio?: boolean
  /** media 表示当前 ZLM track；catalog 表示尚无 track 时采用目录字段。 */
  audioSource?: 'media' | 'catalog'
  ssrc?: string
  transport?: string
}

/**
 * 拉起实时流：后端会发 SIP INVITE、开 ZLM RTP server，并返回各协议播放地址。
 *
 * 注意：**必须先调用本接口**再播放 —— `/api/media/getPlayUrl` 只是拼地址，
 * 它不会拉起流（流不存在时后端会明确报错）。
 */
export function startPlay(deviceId: string, channelId: string) {
  return request<ApiResult<PlayStartResult>>({
    method: 'get',
    url: `/play/start/${deviceId}/${channelId}`
  })
}

export function stopPlay(deviceId: string, channelId: string) {
  return request<ApiResult<{ callId: string; mediaCleanup?: { rtp: string; streams: string } }>>({
    method: 'get',
    url: `/play/stop/${deviceId}/${channelId}`
  })
}

/**
 * 立即抓一帧刷新通道缩略图。
 *
 * 抓帧与存盘都在**后端**完成（后端调 ZLM 的 getSnap 拿到 JPEG 字节，写进
 * 本系统自己的 `snapshot_dir`），前端只触发、不接触图片数据。
 *
 * 另外后端在**每次点播成功时**也会自动抓一帧存下（覆盖旧的），所以正常
 * 情况下不需要前端调这个接口 —— 这里只服务于「抓图」按钮的"马上刷新"语义。
 *
 * 注意：该通道当前必须**有活跃的流**（国标设备按需推流，没在点播时流里
 * 没有数据），否则后端会返回错误。
 */
export function captureSnap(deviceId: string, channelId: string) {
  return request<ApiResult<{ deviceId: string; channelId: string; version: number }>>({
    method: 'get',
    url: `/device/query/snap/${deviceId}/${channelId}`
  })
}

/**
 * 批量查询已保存的通道缩略图。
 *
 * `keys` 是 `deviceId_channelId` 数组；返回只包含**已有缩略图**的通道：
 * `{ "3402..._3402...": "/api/play/snapshot/3402.../3402...?token=...&v=1700000000" }`
 *
 * URL 里的 `v` 是文件 mtime，缩略图更新后 URL 会变，浏览器不会吃老缓存。
 * 一次请求铺满整页缩略图，不用逐通道发请求。
 */
export function listSnapshots(keys: string[]) {
  return request<ApiResult<Record<string, string>>>({
    method: 'get',
    url: '/play/snapshot/list',
    params: { keys: keys.join(',') }
  })
}

/** `{deviceId}_{channelId}` —— 缩略图批量查询的键 */
export function snapshotKey(deviceId: string, channelId: string): string {
  return `${deviceId}_${channelId}`
}

/** 一张录像计划的定时截图（`GET /api/play/snapshot/timed/list` 的列表项） */
export interface TimedSnapshot {
  /** 当天时刻 `HH:mm:ss`（本地时间） */
  time: string
  /** 图片地址，形如 `/api/play/snapshot/timed/{d}/{c}/{YYYYMMDDHHMMSS}?token=...`，可直接放进 `<img src>` */
  url: string
}

/**
 * 按天列出某通道的定时截图。
 *
 * 录像计划开了「定时截图」后，后端在录像进行期间定时从流里取一帧存盘；
 * 这里按天读回来（当天没有就是空列表，不是报错）。
 * `date` 是 `YYYY-MM-DD`（本地时间），缺省为今天。
 */
export function listTimedSnapshots(params: { deviceId: string; channelId: string; date?: string }) {
  return request<ApiResult<{ deviceId: string; channelId: string; date: string; list: TimedSnapshot[] }>>({
    method: 'get',
    url: '/play/snapshot/timed/list',
    params
  })
}

export function getSsrc(deviceId: string, channelId: string) {
  return request<ApiResult<{ ssrc: string }>>({
    method: 'get',
    url: `/play/ssrc/${deviceId}/${channelId}`
  })
}

export function startBroadcast(deviceId: string, channelId: string) {
  return request<ApiResult>({
    method: 'get',
    url: `/play/broadcast/${deviceId}/${channelId}`
  })
}

export function stopBroadcast(deviceId: string, channelId: string) {
  return request<ApiResult>({
    method: 'get',
    url: `/play/broadcast/stop/${deviceId}/${channelId}`
  })
}

export function getPlayUrl(params: { deviceId: string; channelId?: string; protocol?: 'rtsp' | 'rtmp' | 'hls' | 'webrtc' }) {
  return request<ApiResult<{ url: string; streamId: string }>>({
    method: 'get',
    url: '/media/getPlayUrl',
    params
  })
}

/**
 * WebRTC 拉流：后端 `/api/play/webrtc` 只注册了 **POST**，且要求 JSON body
 * 里带 SDP offer（`WebRtcOfferRequest { deviceId, channelId, sdp, type }`），
 * 返回的是 **SDP answer**（`{sdp, type, app, stream}`），不是播放地址。
 *
 * 此前这里写成 GET + query 并声明返回 `{url}`：方法不匹配会 405，
 * 即使改成 GET 参数也进不了 body。当前无页面调用方（直播页用
 * `/api/play/start` 返回的 flv/hls/ws 地址）。
 */
export function postWebrtcPlay(params: {
  deviceId: string
  channelId: string
  sdp: string
  type?: string
}) {
  return request<ApiResult<{ sdp: string; type: string; app: string; stream: string }>>({
    method: 'post',
    url: '/play/webrtc',
    data: { ...params, type: params.type ?? 'offer' }
  })
}

export interface MediaStreamRow {
  /** 国标设备编号（由 `stream` 名 `设备ID_通道ID` 解析；解析不出为空串） */
  deviceId: string
  /** 国标通道编号 */
  channelId: string
  mediaServerId?: string
  schema?: string
  app: string
  stream: string
  vhost?: string
  readerCount?: number
  totalReaderCount?: number
  originType?: number
  aliveSecond?: number
  bytesSpeed?: number
}

export function queryStreams(params: { page?: number; count?: number; query?: string }) {
  return request<ApiResult<{ total: number; list: MediaStreamRow[] }>>({
    method: 'get',
    url: '/device/query/streams',
    params
  })
}

/**
 * 云台控制命令：LEFT/RIGHT/UP/DOWN/STOP/ZOOM_IN/ZOOM_OUT/FOCUS_NEAR/FOCUS_FAR/IRIS_OPEN/IRIS_CLOSE
 * 通过后端 SIP MESSAGE DeviceControl 下发到 GB28181 通道
 */
export function sendPtz(params: {
  deviceId: string
  channelId: string
  /** UP/DOWN/LEFT/RIGHT/STOP/ZOOM_IN/ZOOM_OUT */
  cmd: string
  /** 单一速度（0-255），三个方向共用；需要分别控制时用下面的可选参数 */
  speed?: number
  horizonSpeed?: number
  verticalSpeed?: number
  zoomSpeed?: number
}) {
  const speed = params.speed ?? 50
  return request<ApiResult>({
    method: 'get',
    url: `/front-end/ptz/${params.deviceId}/${params.channelId}`,
    // 参数名必须与后端一致：command + 三个 *Speed。
    // 早期发的是 `cmd`/`speed`，后端一个都绑不上 —— 命令变成"无动作"，
    // 接口却返回成功，云台按钮点了没反应。
    params: {
      command: params.cmd,
      horizonSpeed: params.horizonSpeed ?? speed,
      verticalSpeed: params.verticalSpeed ?? speed,
      zoomSpeed: params.zoomSpeed ?? speed
    }
  })
}

export interface StreamChannel {
  deviceId: string
  channelId: string
  name: string
  online: boolean
  streamUrl?: string
}
