import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'
import type { PlayStartResult } from './live'

/** 分享 token 指向的通道（`GET /api/play/share/info`） */
export interface ShareInfo {
  deviceId: string
  channelId: string
  /** 过期时刻（Unix 秒） */
  expiresAt: number
  /** 设备 / 通道名称（库里查得到才有） */
  deviceName?: string | null
  channelName?: string | null
}

/** `GET /api/play/share` 的返回：目标通道 + token 与有效期 */
export interface ShareCreated extends ShareInfo {
  token: string
  /** 实际生效的秒数（后端夹在 60 秒 … 24 小时） */
  ttl: number
}

/**
 * 生成分享 token。**公开端点**，不需要登录（B53：分享的创建不要求登录，
 * 查看与播放本来就只凭 token）。
 */
export function createShare(params: { deviceId: string; channelId: string; ttl?: number }) {
  return request<ApiResult<ShareCreated>>({
    method: 'get',
    url: '/play/share',
    params
  })
}

/** 校验分享 token 并取回它指向的通道；token 无效或过期时后端回业务错误。 */
export function getShareInfo(token: string) {
  return request<ApiResult<ShareInfo>>({
    method: 'get',
    url: '/play/share/info',
    params: { token }
  })
}

/** 凭分享 token 拉起直播（不需要登录），返回与 `/api/play/start` 同一套播放地址。 */
export function startSharePlay(token: string) {
  return request<ApiResult<PlayStartResult>>({
    method: 'get',
    url: '/play/share/start',
    params: { token }
  })
}

/** 结束这次分享播放（对话内 BYE + 关收流端口）。 */
export function stopSharePlay(token: string) {
  return request<ApiResult<{ mediaCleanup?: { rtp: string; streams: string } }>>({
    method: 'get',
    url: '/play/share/stop',
    params: { token }
  })
}

/** 落地页地址（hash 路由，与部署在同源根路径下） */
export function sharePageUrl(token: string): string {
  return `${window.location.origin}${window.location.pathname}#/share?token=${encodeURIComponent(token)}`
}
