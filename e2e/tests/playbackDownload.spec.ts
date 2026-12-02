import { test, expect } from '@playwright/test'

for (const complete of [true, false]) {
  test(`设备录像下载可${complete ? '保存完成文件' : '取消'}`, async ({ page }) => {
    const deviceId = '34020000001320000991'
    const channelId = '34020000001310000991'
    const startTime = '2026-10-18T10:00:00'
    const endTime = '2026-10-18T10:01:00'
    let stopped = false
    let progressQueries = 0
    await page.route('**/gb_record/query/**', (route) => route.fulfill({
      json: { code: 0, data: { total: 1, list: [{ deviceId: channelId, channelId, name: '验收录像', startTime, endTime }] } }
    }))
    await page.route(`**/gb_record/download/start/${deviceId}/${channelId}?*`, (route) => {
      const params = new URL(route.request().url()).searchParams
      expect(params.get('startTime')).toBe(startTime)
      expect(params.get('endTime')).toBe(endTime)
      return route.fulfill({ json: { code: 0, data: { streamId: 'demo', status: 'downloading' } } })
    })
    await page.route(`**/gb_record/download/progress/${deviceId}/${channelId}/demo`, (route) => {
      if (complete && ++progressQueries === 1) return route.fulfill({ status: 503 })
      return route.fulfill({ json: { code: 0, data: complete
        ? { status: 'completed', progress: 100, fileName: 'demo.mp4', downloadUrl: '/api/gb_record/download/file/demo' }
        : { status: stopped ? 'finalizing' : 'downloading', progress: 50 } } })
    })
    await page.route(`**/gb_record/download/stop/${deviceId}/${channelId}/demo`, (route) => {
      stopped = true
      return route.fulfill({ json: { code: 0 } })
    })
    await page.route('**/gb_record/download/file/demo', (route) => {
      expect(route.request().headers()['access-token']).toBeTruthy()
      return route.fulfill({ body: 'sample-mp4', contentType: 'video/mp4' })
    })

    await page.goto('/#/playback')
    await page.getByPlaceholder('国标设备ID').fill(deviceId)
    await page.getByPlaceholder('国标通道ID').fill(channelId)
    await page.getByRole('button', { name: '检索' }).click()
    const row = page.getByRole('row').filter({ hasText: '验收录像' })
    await row.getByRole('button', { name: '下载' }).click()
    const dialog = page.getByRole('dialog', { name: '设备录像下载' })
    if (complete) {
      await dialog.getByRole('button', { name: '重试查询' }).click()
      await expect(dialog).toContainText('文件已就绪')
      const downloadPromise = page.waitForEvent('download')
      await dialog.getByRole('button', { name: '保存文件' }).click()
      expect((await downloadPromise).suggestedFilename()).toBe('demo.mp4')
    } else {
      await expect(dialog).toContainText('50%')
      await dialog.getByRole('button', { name: '取消下载' }).click()
      await expect(dialog).toContainText('下载已停止')
      expect(stopped).toBe(true)
    }
  })
}
