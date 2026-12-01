import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'

export interface PlaybackRecoveryItem {
  streamId: string
  /** 这一行是回放还是录像下载（两者都写恢复日志）。只剩内存条目时没有这个字段。 */
  streamType?: 'playback' | 'download'
  deviceId: string
  channelId: string
  callId: string | null
  status: 'cleanup_pending' | 'recovery_required'
  deviceResult: 'unconfirmed'
  retryable: boolean
  retryReason?: string
  signalingRoute?: 'matched' | 'unverified'
}

/** 媒体节点上没关掉、等着后台重试的收流端口。 */
export interface MediaCleanupItem {
  streamId: string
  node: string | null
  port: number | null
  reason: string
  attempts: number
  failedForSecs: number
  nextRetryInSecs: number
}

export function listPlaybackRecovery(offset: number, limit: number) {
  return request<ApiResult<{
    items: PlaybackRecoveryItem[]; total: number; offset: number; limit: number
    mediaCleanup?: MediaCleanupItem[]
  }>>({
    method: 'get', url: '/playback/recovery', params: { offset, limit }
  })
}

export function retryPlaybackRecovery(streamId: string) {
  return request<ApiResult<{ status: string; deviceResult: string; message: string }>>({
    method: 'post', url: `/playback/recovery/${encodeURIComponent(streamId)}/retry`
  })
}
