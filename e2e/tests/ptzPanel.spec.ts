import { expect, test } from '@playwright/test'

test('云台面板使用通用通道预置位接口并呈现设备应答', async ({ page }) => {
  const channel = { id: 91, deviceId: '34020000001320000919', channelId: '34020000001310000919', name: '云台验收通道' }
  await page.route('**/common/channel/list?*', (route) => route.fulfill({
    json: { code: 0, data: { list: [channel], total: 1 } }
  }))
  const movement: string[] = []
  await page.route('**/common/channel/front-end/ptz?*', (route) => {
    const query = new URL(route.request().url()).searchParams
    expect(query.get('channel_id')).toBe('91')
    movement.push(query.get('command') ?? '')
    return route.fulfill({ json: { code: 0, data: { sipSent: true } } })
  })
  const sequences: string[] = []
  await page.route(/\/common\/channel\/front-end\/(tour|scan)\/start\?/, (route) => {
    const url = new URL(route.request().url())
    expect(url.searchParams.get('standard')).toBe('true')
    expect(url.searchParams.get('channel_id')).toBe('91')
    sequences.push(url.pathname)
    return route.fulfill({ json: { code: 0, data: { sipSent: true, deviceResult: { status: 'sent' } } } })
  })
  let calls = 0
  await page.route('**/common/channel/front-end/preset/query?*', (route) => {
    const params = new URL(route.request().url()).searchParams
    expect(params.get('channel_id')).toBe('91')
    expect(params.get('wait_result')).toBe('true')
    calls++
    return route.fulfill({ json: { code: 0, data: {
      presets: [{ presetId: 3, presetName: '东门' }], sipSent: true, deviceResult: { status: 'confirmed' }
    } } })
  })
  await page.goto('/#/channel')
  await page.getByRole('row').filter({ hasText: channel.name }).getByRole('button', { name: '播放', exact: true }).click()
  const up = page.getByTitle('向上', { exact: true })
  await up.dispatchEvent('mousedown')
  await expect.poll(() => movement.includes('UP')).toBe(true)
  await up.dispatchEvent('mouseup')
  await expect.poll(() => movement.at(-1)).toBe('STOP')
  await page.getByRole('button', { name: '云台扩展' }).click()
  const panel = page.getByRole('region', { name: '云台扩展' })
  await panel.getByRole('button', { name: '查询预置位' }).click()
  await expect(panel.getByRole('button', { name: /东门/ })).toBeVisible()
  await expect(panel).toContainText('设备已确认')
  expect(calls).toBe(1)
  await panel.getByRole('tab', { name: '巡航' }).click()
  await panel.getByRole('button', { name: '开始巡航' }).click()
  await expect(panel).toContainText('已发送，设备执行未确认')
  await panel.getByRole('tab', { name: '扫描' }).click()
  await panel.getByRole('button', { name: '开始扫描' }).click()
  await expect.poll(() => sequences.map((path) => path.split('/').slice(-2).join('/'))).toEqual([
    'tour/start', 'scan/start'
  ])
})
