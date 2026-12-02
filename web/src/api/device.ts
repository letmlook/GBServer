import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'

export interface DeviceQueryParams {
  page?: number
  count?: number
  query?: string
  status?: string
}

export function queryDevices(params: DeviceQueryParams) {
  return request<ApiResult<{ total: number; list: DeviceRecord[] }>>({
    method: 'get',
    url: '/device/query/devices',
    params
  })
}

export function queryDeviceOne(deviceId: string) {
  return request<ApiResult<DeviceRecord>>({
    method: 'get',
    url: `/device/query/devices/${deviceId}`
  })
}

export function deleteDevice(deviceId: string) {
  return request<ApiResult>({
    method: 'delete',
    url: `/device/query/devices/${deviceId}/delete`
  })
}

export interface CatalogSyncResult {
  deviceId: string
  targetId: string
  sn: number
  mode: 'full' | 'filtered'
  syncState: 'waiting' | 'receiving' | 'done' | 'failed'
  totalChannels: number
  receivedChannels: number
  channelCount: number
  error?: string | null
  message: string
}

export function sync(deviceId: string) {
  return request<ApiResult<CatalogSyncResult>>({
    method: 'get',
    url: `/device/query/devices/${deviceId}/sync`
  })
}

export function syncCatalogRange(deviceId: string, startTime?: string, endTime?: string, targetId?: string) {
  return request<ApiResult<CatalogSyncResult>>({
    method: 'get',
    url: `/device/query/devices/${encodeURIComponent(deviceId)}/sync-range`,
    params: { startTime, endTime, targetId },
    timeout: 15000
  })
}

export function syncStatus(deviceId: string) {
  return request<ApiResult<{ total: number; current: number; errorMsg?: string }>>({
    method: 'get',
    url: '/device/query/sync_status',
    params: { deviceId }
  })
}

export interface CatalogRegion {
  deviceId: string
  regionId: string
  name: string
  updateTime: string
}

export function queryCatalogRegions(deviceId: string) {
  return request<ApiResult<CatalogRegion[]>>({
    method: 'get',
    url: `/device/query/devices/${encodeURIComponent(deviceId)}/regions`
  })
}

export interface DeviceCommandResult {
  status: 'not_sent' | 'sent' | 'confirmed' | 'rejected' | 'unconfirmed'
  sn?: number
  resultCode?: string | null
}

export interface DeviceTransportResult {
  deviceId: string
  streamMode: string
  updated: number
  sipSent: boolean
  sipError?: string | null
  deviceResult: DeviceCommandResult
}

export interface DeviceGuardResult {
  deviceId: string
  guardCmd: 'SetGuard' | 'ResetGuard'
  sipSent: boolean
  deviceResult: DeviceCommandResult
}

export function updateDeviceTransport(deviceId: string, streamMode: string, waitResult = false) {
  return request<ApiResult<DeviceTransportResult>>({
    method: 'post',
    url: `/device/query/transport/${deviceId}/${streamMode}`,
    params: { waitResult }
  })
}

export function setGuard(deviceId: string) {
  return request<ApiResult<DeviceGuardResult>>({
    method: 'get',
    url: '/device/control/guard',
    params: { deviceId, guardCmd: 'SetGuard', waitResult: true }
  })
}

export function resetGuard(deviceId: string) {
  return request<ApiResult<DeviceGuardResult>>({
    method: 'get',
    url: '/device/control/guard',
    params: { deviceId, guardCmd: 'ResetGuard', waitResult: true }
  })
}

export function subscribeCatalog(params: { id: string; cycle?: number }) {
  return request<ApiResult>({
    method: 'get',
    url: '/device/query/subscribe/catalog',
    params
  })
}

export function subscribeMobilePosition(params: { id: string; cycle?: number; interval?: number }) {
  return request<ApiResult>({
    method: 'get',
    url: '/device/query/subscribe/mobile-position',
    params
  })
}

export function queryBasicParam(deviceId: string) {
  return request<ApiResult>({
    method: 'get',
    url: `/device/config/query/${deviceId}/BasicParam`
  })
}

export function add(data: Partial<DeviceRecord>) {
  return request<ApiResult>({
    method: 'post',
    url: '/device/query/device/add',
    data
  })
}

export function update(data: Partial<DeviceRecord>) {
  return request<ApiResult>({
    method: 'post',
    url: '/device/query/device/update',
    data
  })
}

export function queryChannels(deviceId: string, params: DeviceQueryParams & { online?: boolean; channelType?: number }) {
  return request<ApiResult<{ total: number; list: ChannelRecord[] }>>({
    method: 'get',
    url: `/device/query/devices/${deviceId}/channels`,
    params
  })
}

export interface ChannelLiveQueryData {
  device_name?: string | null
  manufacturer?: string | null
  model?: string | null
  firmware?: string | null
  online?: string | null
  status?: string | null
  reason?: string | null
  encode?: string | null
  record?: string | null
  device_time?: string | null
}

export interface DeviceLiveQueryResult {
  deviceId: string
  source: 'live' | 'cache'
  data?: ChannelLiveQueryData
  status?: string
  message?: string
}

export function queryDeviceLive(deviceId: string, kind: 'info' | 'status') {
  return request<ApiResult<DeviceLiveQueryResult>>({
    method: 'get',
    url: `/device/query/${kind}/${encodeURIComponent(deviceId)}`,
    timeout: 20000
  })
}

export function queryChannelLive(deviceId: string, channelId: string, kind: 'info' | 'status') {
  return request<ApiResult<{ deviceId: string; channelId: string; source: 'live'; data: ChannelLiveQueryData }>>({
    method: 'get',
    url: `/device/query/devices/${encodeURIComponent(deviceId)}/channels/${encodeURIComponent(channelId)}/${kind}`,
    timeout: 20000
  })
}

export function queryChannelTree(deviceId: string, params: DeviceQueryParams & { parentId?: string; onlyCatalog?: boolean }) {
  return request<ApiResult<{ total: number; list: ChannelRecord[] }>>({
    method: 'get',
    url: `/device/query/tree/${deviceId}`,
    params
  })
}

export function queryDeviceTree(deviceId: string, params: DeviceQueryParams & { parentId?: string; onlyCatalog?: boolean }) {
  return request<ApiResult<{ total: number; list: ChannelRecord[] }>>({
    method: 'get',
    url: `/device/query/tree/${deviceId}`,
    params
  })
}

export function querySubChannels(deviceId: string, parentId: string) {
  return request<ApiResult<{ total: number; list: ChannelRecord[] }>>({
    method: 'get',
    url: `/device/query/sub_channels/${encodeURIComponent(deviceId)}/${encodeURIComponent(parentId)}/channels`
  })
}

export interface DeviceRecordControlResult {
  deviceId: string
  channelId: string
  recordCmd: string
  recording: boolean | null
  sipSent: boolean
  deviceResult: DeviceCommandResult
  message: string
}

export function deviceRecord(params: { deviceId: string; channelId: string; recordCmdStr: string }) {
  return request<ApiResult<DeviceRecordControlResult>>({
    method: 'get',
    url: '/device/control/record',
    params
  })
}

/**
 * 平台 ↔ 设备的 SIP 往返延迟快照（GET /api/device/query/latency）。
 *
 * 后端由 SIP 探针循环写进程内注册表。传入当前页的 deviceId 后只返回这些
 * 设备的样本（不传则返回全部）—— 设备上千时轮询体量才不会失控。
 */
export function queryDeviceLatency(deviceIds?: string[]) {
  return request<ApiResult<{ list: DeviceLatency[]; probeIntervalSecs: number }>>({
    method: 'get',
    url: '/device/query/latency',
    params: deviceIds && deviceIds.length ? { deviceIds: deviceIds.join(',') } : undefined
  })
}

export interface DeviceLatency {
  deviceId: string
  /** 最近若干次采样的平均往返延迟（ms）；没有成功样本时为 null */
  rttMs: number | null
  /** 最近一次成功的原始样本（ms）——探针失败时保留上次成功值 */
  lastMs: number | null
  minMs: number | null
  maxMs: number | null
  /** 窗口内丢包率（%） */
  lossPct: number
  /** 最近一次探针是否拿到成功响应 */
  ok: boolean
  failStreak: number
  /** 最近一次结算时间（unix 秒） */
  measuredAt: number | null
  samples: number
}

export interface DeviceRecord {
  gbVersion?: string | null
  id?: number
  deviceId: string
  name?: string
  manufacturer?: string
  model?: string
  firmware?: string
  transport?: string
  streamMode?: string
  ip?: string
  port?: number
  expires?: number
  heartBeatInterval?: number
  heartBeatCount?: number
  registerTime?: string
  updateTime?: string
  createTime?: string
  /** 后端返回的键名就是 `onLine`（大写 `L`） */
  onLine?: number | boolean
  /** 兼容其它来源；页面 isOnline() 两个都认 */
  online?: number | boolean
  channelCount?: number
  mediaServerId?: string
  sdpIp?: string
  status?: string
  gbId?: string
  gbDeviceId?: string
  treePath?: string
}

export interface ChannelRecord {
  id?: number
  deviceId: string
  channelId: string
  name?: string
  manufacturer?: string
  model?: string
  owner?: string
  civilCode?: string
  address?: string
  status?: string
  secrecy?: number | null
  gbSecrecy?: number | null
  parental?: number | null
  gbParental?: number | null
  pointType?: number | null
  installTime?: string | null
  contactInfo?: string | null
  recordSaveDays?: number | null
  longitude?: number
  latitude?: number
  streamIdentification?: string
  channelType?: number
  hasAudio?: boolean
  subCount?: number
  parentId?: string
  audio?: boolean
  registerStatus?: string
}
