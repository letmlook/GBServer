import { test, expect } from '@playwright/test'

test('地图显示位置缓存与轨迹，并分别反馈订阅保存和发送', async ({ page }) => {
  const id = '34020000001320000001'
  const position = { time: '2026-12-02T04:00:00Z', longitude: 116.4, latitude: 39.9 }
  await page.route('**/position/latest?*', (route) => route.fulfill({ json: { code: 0, data: null } }))
  await page.route(`**/position/realtime/${id}`, (route) => route.fulfill({
    json: { code: 0, data: { position, source: 'cache', message: '设备离线' } }
  }))
  await page.route((url) => url.pathname.endsWith(`/position/history/${id}`), (route) => {
    expect(new URL(route.request().url()).searchParams.has('channelId')).toBe(false)
    return route.fulfill({ json: {
      code: 0, data: { list: [
        { ...position, timestamp: '2026-12-02T04:00:00Z' },
        { longitude: 116.5, latitude: 40, timestamp: '2026-12-02T05:00:00Z' }
      ] }
    } })
  })
  await page.route(`**/position/subscribe/${id}?*`, (route) => route.fulfill({
    json: { code: 0, data: { subscribeSent: false, message: '设备离线' } }
  }))

  await page.goto('/#/map', { waitUntil: 'domcontentloaded' })
  await page.getByRole('button', { name: '移动位置' }).click()
  const panel = page.getByRole('region', { name: '移动位置' })
  await panel.getByPlaceholder('设备国标 ID').fill(id)
  await panel.getByRole('button', { name: '最新位置' }).click()
  await expect(panel).toContainText('暂无位置记录')
  await panel.getByRole('button', { name: '实时查询' }).click()
  await expect(panel).toContainText('缓存位置')
  await expect(panel).toContainText('设备离线')
  await panel.getByRole('button', { name: '查询轨迹' }).click()
  await expect(panel).toContainText('2 个位置点')
  await panel.getByRole('button', { name: '保存订阅' }).click()
  await expect(panel).toContainText('订阅已保存，发送未确认')
})
