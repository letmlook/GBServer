import type { ChannelRecord } from '@/api/device'

type Region = { regionId: string; name: string }
export interface RegionTreeNode {
  key: string
  label: string
  kind: 'region' | 'channel' | 'device' | 'unassigned'
  children: RegionTreeNode[]
  channel?: ChannelRecord
}

// Keep device-self entries: some standalone cameras play on their own ID.
export function visibleCatalogChannels(channels: ChannelRecord[], regions: Region[]): ChannelRecord[] {
  const regionIds = new Set(regions.map((region) => region.regionId))
  return channels.filter((channel) => {
    const id = String(channel.channelId ?? '')
    return !regionIds.has(id) && !/^(?:\d{2}|\d{4}|\d{6}|\d{8})$/.test(id)
  })
}

// Link only explicit region IDs and the reported civil code. Missing
// intermediate regions are not invented and ambiguous finer levels remain
// unassigned to that finer level.
export function buildRegionTree(regions: Region[], channels: ChannelRecord[], deviceId: string): RegionTreeNode[] {
  const nodes = new Map<string, RegionTreeNode>()
  const roots: RegionTreeNode[] = []
  for (const region of [...regions].sort((a, b) => a.regionId.length - b.regionId.length || a.regionId.localeCompare(b.regionId))) {
    if (!/^(?:\d{2}|\d{4}|\d{6}|\d{8})$/.test(region.regionId) || nodes.has(region.regionId)) continue
    const node: RegionTreeNode = { key: `region:${region.regionId}`, label: `${region.name} (${region.regionId})`, kind: 'region', children: [] }
    const parent = [...nodes.entries()].filter(([id]) => region.regionId.startsWith(id) && id.length < region.regionId.length).sort((a, b) => b[0].length - a[0].length)[0]?.[1]
    if (parent) parent.children.push(node)
    else roots.push(node)
    nodes.set(region.regionId, node)
  }
  const unassigned: RegionTreeNode = { key: 'unassigned', label: '未关联区域', kind: 'unassigned', children: [] }
  for (const channel of channels) {
    if (!channel.channelId || nodes.has(channel.channelId)) continue
    const kind = channel.channelId === deviceId ? 'device' : 'channel'
    const node: RegionTreeNode = { key: `${kind}:${channel.channelId}`, label: `${kind === 'device' ? '设备' : '通道'} · ${channel.name || channel.channelId}`, kind, channel, children: [] }
    const civilCode = channel.civilCode || ''
    const parent = [...nodes.entries()].filter(([id]) => civilCode.startsWith(id)).sort((a, b) => b[0].length - a[0].length)[0]?.[1]
    ;(parent || unassigned).children.push(node)
  }
  if (unassigned.children.length) roots.push(unassigned)
  return roots
}
