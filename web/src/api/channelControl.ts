import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'
import { queryDeviceTree } from '@/api/device'

export interface ChannelControlTarget {
  id?: number
  deviceId: string
  channelId: string
}

interface ChannelControlResult {
  presets?: { presetId: number; presetName: string }[]
  sipSent?: boolean
  deviceResult?: { status: 'confirmed' | 'rejected' | 'unconfirmed' | 'not_sent' | 'sent' }
}

export async function resolveChannelControlId(target: ChannelControlTarget) {
  if (target.id) return target.id
  const { data } = await queryDeviceTree(target.deviceId, {})
  const match = data?.list.find((channel) =>
    channel.deviceId === target.deviceId && channel.channelId === target.channelId
  )
  if (!match?.id) throw new Error('没有找到该设备的通道')
  return match.id
}

export function sendChannelControl(
  channelId: number,
  action: string,
  params: Record<string, string | boolean | number | undefined> = {}
) {
  return request<ApiResult<ChannelControlResult>>({
    method: 'get',
    url: `/common/channel/front-end/${action}`,
    params: { channel_id: channelId, ...params }
  })
}
