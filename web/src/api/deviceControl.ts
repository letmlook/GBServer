import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'
import type { DeviceCommandResult } from '@/api/device'

type Params = Record<string, string | number | boolean | undefined>
export interface DeviceControlResult {
  sipSent?: boolean
  saved?: boolean
  deviceResult?: DeviceCommandResult
}

export const deviceResultLabels: Record<string, string> = {
  sent: '已发送，等待设备执行',
  confirmed: '设备已执行',
  rejected: '设备拒绝执行',
  unconfirmed: '设备执行未确认',
  not_sent: '命令未发送'
}

export interface DeviceConfiguration extends Record<string, unknown> {
  xml?: string
  message?: string
  status?: string
}

export function readDeviceConfiguration(deviceId: string, type: string, custom: boolean) {
  return request<ApiResult<DeviceConfiguration>>({
    url: custom ? '/device/config/query' : `/device/config/query/${type}`,
    params: { deviceId, configType: custom ? type : undefined }
  })
}

export function sendDeviceConfiguration(deviceId: string, type: string, fields: Params) {
  return request<ApiResult<DeviceControlResult>>({
    url: `/device/config/set/${type}`,
    params: { deviceId, waitResult: true, ...fields }
  })
}

export function updateDeviceConfiguration(deviceId: string, configType: string, configData: Record<string, unknown>) {
  return request<ApiResult<DeviceControlResult>>({
    method: 'post', url: '/device/config/update',
    data: { deviceId, configType, configData, waitResult: true }
  })
}

export function sendDeviceControl(deviceId: string, action: string, params: Params) {
  const teleboot = action === 'teleboot'
  return request<ApiResult<DeviceControlResult>>({
    url: teleboot ? `/device/control/teleboot/${encodeURIComponent(deviceId)}` : `/device/control/${action}`,
    params: { deviceId: teleboot ? undefined : deviceId, waitResult: true, ...params }
  })
}

export function sendBatchControl(
  deviceIds: string[],
  command: string,
  channelId: string | undefined,
  waitResult: boolean
) {
  return request<ApiResult<{ results: (DeviceControlResult & { device_id: string; message?: string })[] }>>({
    method: 'post', url: '/device/batch/control', data: { deviceIds, command, channelId, waitResult }
  })
}

export function getKeepaliveStatistics() {
  return request<ApiResult<{ online: number; offline: number; total: number; onlineRate: number }>>({
    url: '/device/query/statistics/keepalive'
  })
}

export function getRegistrationStatistics() {
  return request<ApiResult<{ todayRegister: number; totalDevices: number; activeDevices: number; inactiveDevices: number }>>({
    url: '/device/query/statistics/register'
  })
}
