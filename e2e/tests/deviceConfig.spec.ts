import { expect, test } from '@playwright/test'

test('设备配置查询后可下发改动，并区分发送与执行结果', async ({ page }) => {
  const deviceId = '34020000001320000103'
  await page.route('**/device/query/devices?*', (route) => route.fulfill({
    json: { code: 0, data: { total: 1, list: [{ deviceId, name: '配置验收设备', onLine: true }] } }
  }))
  await page.route('**/device/config/query/basicParam?*', (route) => route.fulfill({
    json: { code: 0, data: { source: 'live', Name: '旧名称', xml: '<Response/>' } }
  }))
  const states = ['sent', 'unconfirmed', 'confirmed']
  let changes = 0
  await page.route('**/device/config/set/basicParam?*', (route) => {
    const params = new URL(route.request().url()).searchParams
    expect(params.get('deviceId')).toBe(deviceId)
    expect(params.get('name')).toMatch(/^新名称/)
    expect(params.get('waitResult')).toBe('true')
    return route.fulfill({ json: { code: 0, data: { sipSent: true, deviceResult: { status: states[changes++] } } } })
  })
  await page.goto('/#/device')
  const row = page.getByRole('row').filter({ hasText: '配置验收设备' })
  await row.getByRole('button', { name: '设备配置' }).click()
  const dialog = page.getByRole('dialog', { name: '设备配置' })
  await dialog.getByRole('button', { name: '查询设备配置' }).click()
  await expect(dialog.getByRole('textbox', { name: '设备名称' })).toHaveValue('旧名称')
  for (const [index, text] of ['已发送，等待设备执行', '设备执行未确认', '设备已执行'].entries()) {
    await dialog.getByRole('textbox', { name: '设备名称' }).fill(`新名称${index}`)
    await dialog.getByRole('button', { name: '下发配置' }).click()
    await expect(dialog).toContainText(text)
  }
  expect(changes).toBe(3)
})

test('设备控制区分下发和执行结果，并展示注册与保活统计', async ({ page }) => {
  const deviceId = '34020000001320000104'
  await page.route('**/device/query/devices?*', (route) => route.fulfill({
    json: { code: 0, data: { total: 1, list: [{ deviceId, name: '控制验收设备', onLine: true }] } }
  }))
  await page.route('**/device/query/statistics/keepalive', (route) => route.fulfill({
    json: { code: 0, data: { online: 2, offline: 3, onlineRate: 40 } }
  }))
  await page.route('**/device/query/statistics/register', (route) => route.fulfill({
    json: { code: 0, data: { todayRegister: 1, totalDevices: 5, activeDevices: 2, inactiveDevices: 3 } }
  }))
  let sent = false
  await page.route('**/device/control/i_frame?*', (route) => {
    const params = new URL(route.request().url()).searchParams
    expect(params.get('deviceId')).toBe(deviceId)
    expect(params.get('waitResult')).toBe('true')
    sent = true
    return route.fulfill({ json: { code: 0, data: { sipSent: true, deviceResult: { status: 'unconfirmed' } } } })
  })

  await page.goto('/#/device')
  await page.getByRole('button', { name: '设备统计' }).click()
  const stats = page.getByRole('dialog', { name: '设备统计' })
  await expect(stats).toContainText('40%')
  await expect(stats).toContainText('今日新增')
  await stats.getByRole('button', { name: '关闭此对话框' }).click()

  const row = page.getByRole('row').filter({ hasText: '控制验收设备' })
  await row.getByRole('button', { name: '设备控制' }).click()
  const dialog = page.getByRole('dialog', { name: '设备控制' })
  await dialog.getByRole('combobox', { name: '控制命令' }).click()
  await page.getByRole('option', { name: '请求关键帧' }).click()
  await dialog.getByRole('textbox', { name: '通道国标 ID' }).fill('34020000001310000104')
  await dialog.getByRole('button', { name: '发送命令' }).click()
  await expect(dialog).toContainText('设备执行未确认')
  expect(sent).toBe(true)
})
