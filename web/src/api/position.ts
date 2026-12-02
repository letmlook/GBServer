import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'

export interface PositionPoint {
  latitude?: number | null
  longitude?: number | null
  time?: string | null
  timestamp?: string | null
}

function devicePath(action: string, deviceId: string) {
  return `/position/${action}/${encodeURIComponent(deviceId)}`
}

export function getLatestPosition(deviceId: string) {
  return request<ApiResult<PositionPoint | null>>({
    method: 'get', url: '/position/latest', params: { deviceId }
  })
}

export function getRealtimePosition(deviceId: string) {
  return request<ApiResult<{ source: 'live' | 'cache'; position: PositionPoint | null; message?: string }>>({
    method: 'get', url: devicePath('realtime', deviceId)
  })
}

export function getPositionHistory(deviceId: string, params: { start?: string; end?: string }) {
  return request<ApiResult<{ list: PositionPoint[] }>>({
    method: 'get', url: devicePath('history', deviceId), params
  })
}

export function subscribePosition(deviceId: string, params: { expires: number; interval: number }) {
  return request<ApiResult<{ subscribeSent: boolean; message?: string }>>({
    method: 'get', url: devicePath('subscribe', deviceId), params
  })
}
