import { test, expect } from '@playwright/test'

test('管理员可查看待清理回放并重试，失败时保留记录', async ({ page }) => {
  let attempts = 0
  let present = true
  await page.route('**/user/userInfo', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { id: 1, username: 'admin', role: { id: 1, name: 'admin', authority: '0' } }
  } }))
  await page.route('**/playback/recovery?*', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { total: present ? 1 : 0, offset: 0, limit: 20, items: present ? [
      { streamId: 'recover-stream', deviceId: 'device-1', channelId: 'channel-1', callId: 'call-1', status: 'cleanup_pending', deviceResult: 'unconfirmed' }
    ] : [] }
  } }))
  await page.route('**/playback/recovery/recover-stream/retry', route => {
    attempts++
    if (attempts === 1) return route.fulfill({ json: { code: -1, msg: 'BYE 发送失败', data: null } })
    present = false
    return route.fulfill({ json: { code: 0, msg: '成功', data: { status: 'local_cleanup_complete', deviceResult: 'unconfirmed' } } })
  })
  await page.goto('/#/operations/systemInfo', { waitUntil: 'domcontentloaded' })
  const card = page.getByTestId('playback-recovery')
  await expect(card).toContainText('recover-stream')
  await card.getByRole('button', { name: '重试清理' }).click()
  await expect(card).toContainText('recover-stream')
  await card.getByRole('button', { name: '重试清理' }).click()
  await expect(card).not.toContainText('recover-stream')
  await expect(page.getByText('本地清理已完成，设备执行结果未确认')).toBeVisible()
  expect(attempts).toBe(2)
})

test('没关掉的收流端口列在待清理卡片里', async ({ page }) => {
  let pending = true
  await page.route('**/user/userInfo', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { id: 1, username: 'admin', role: { id: 1, name: 'admin', authority: '0' } }
  } }))
  await page.route('**/playback/recovery?*', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { total: 0, offset: 0, limit: 20, items: [], mediaCleanup: pending ? [
      { streamId: 'download-dev-ch-1700000000', node: 'primary', port: 30000, reason: '对话已结束，收流端口没关掉', attempts: 2, failedForSecs: 125, nextRetryInSecs: 60 },
      { streamId: 'playback-dev-ch-1700000001', node: null, port: null, reason: '重启前遗留的收流端口', attempts: 0, failedForSecs: 3, nextRetryInSecs: 15 }
    ] : [] }
  } }))
  await page.goto('/#/operations/systemInfo', { waitUntil: 'domcontentloaded' })
  const card = page.getByTestId('playback-recovery')
  const media = card.getByTestId('media-cleanup')
  await expect(media).toContainText('没关掉的收流端口')
  const first = media.getByRole('row').filter({ hasText: 'download-dev-ch-1700000000' })
  await expect(first).toContainText('primary')
  await expect(first).toContainText('30000')
  await expect(first).toContainText('2 次')
  await expect(first).toContainText('2 分钟')
  await expect(first).toContainText('约 1 分钟后')
  const second = media.getByRole('row').filter({ hasText: 'playback-dev-ch-1700000001' })
  // 节点和端口不知道时如实留空。
  await expect(second).toContainText('—')
  await expect(second).toContainText('0 次')
  await expect(second).toContainText('约 15 秒后')
  // 这一列没有可重试的动作。
  await expect(media.getByRole('button')).toHaveCount(0)
  pending = false
  await page.getByRole('button', { name: '刷新' }).click()
  await expect(media).toHaveCount(0)
})

test('普通用户不显示管理员回放恢复入口', async ({ page }) => {
  let recoveryRequests = 0
  await page.route('**/user/userInfo', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { id: 2, username: 'viewer', role: { id: 2, name: 'viewer', authority: '9' } }
  } }))
  await page.route('**/playback/recovery?*', route => { recoveryRequests++; return route.abort() })
  const userInfo = page.waitForResponse(response => response.url().includes('/user/userInfo'))
  await page.goto('/#/operations/systemInfo', { waitUntil: 'domcontentloaded' })
  await userInfo
  await expect(page.locator('.metric-card').first()).toBeVisible()
  await expect(page.getByTestId('playback-recovery')).toHaveCount(0)
  expect(recoveryRequests).toBe(0)
})

test('待清理列表分页和加载失败可见', async ({ page }) => {
  let fail = false
  await page.route('**/user/userInfo', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { id: 1, username: 'admin', role: { id: 1, name: 'admin' } }
  } }))
  await page.route('**/playback/recovery?*', route => {
    if (fail) return route.fulfill({ status: 500, json: { code: 500, msg: '不可用', data: null } })
    const offset = Number(new URL(route.request().url()).searchParams.get('offset'))
    return route.fulfill({ json: { code: 0, msg: '成功', data: {
      total: 21, offset, limit: 20, items: [{ streamId: `stream-${offset}`, deviceId: 'dev', channelId: 'ch', callId: 'call', status: 'cleanup_pending', deviceResult: 'unconfirmed' }]
    } } })
  })
  await page.goto('/#/operations/systemInfo', { waitUntil: 'domcontentloaded' })
  const card = page.getByTestId('playback-recovery')
  await expect(card).toContainText('stream-0')
  await card.locator('.btn-next').click()
  await expect(card).toContainText('stream-20')
  fail = true
  await page.getByRole('button', { name: '刷新' }).click()
  await expect(card).toContainText('待清理会话加载失败，请重试')
})

test('重启后保留的记录说明受阻原因，可重试的直接重试', async ({ page }) => {
  const reasons = {
    'persisted-stream': '等待媒体节点可达以清理收流端口',
    'unverified-stream': 'TCP 信令对话需设备重新注册后才能重试',
    'shared-stream': '多节点模式下归属未知；重试前请确认该回放不属于其他节点'
  }
  await page.route('**/user/userInfo', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { id: 1, username: 'admin', role: { id: 1, name: 'admin', authority: '0' } }
  } }))
  await page.route('**/playback/recovery?*', route => route.fulfill({ json: {
    code: 0, msg: '成功', data: { total: 3, offset: 0, limit: 20, items: [{
      streamId: 'persisted-stream', deviceId: 'dev', channelId: 'ch', callId: 'call', status: 'recovery_required',
      streamType: 'download',
      deviceResult: 'unconfirmed', retryable: true, retryReason: reasons['persisted-stream'], signalingRoute: 'matched'
    }, {
      streamId: 'unverified-stream', deviceId: 'dev2', channelId: 'ch2', callId: 'call2', status: 'recovery_required',
      deviceResult: 'unconfirmed', retryable: false, retryReason: reasons['unverified-stream'], signalingRoute: 'unverified'
    }, {
      streamId: 'shared-stream', deviceId: 'dev3', channelId: 'ch3', callId: 'call3', status: 'recovery_required',
      deviceResult: 'unconfirmed', retryable: true, retryReason: reasons['shared-stream'], signalingRoute: 'unverified'
    }] }
  } }))
  const retried: string[] = []
  await page.route('**/playback/recovery/**/retry', route => {
    retried.push(decodeURIComponent(new URL(route.request().url()).pathname.split('/recovery/')[1].split('/')[0]))
    return route.fulfill({ json: { code: 0, msg: '成功', data: {
      status: 'local_cleanup_complete', deviceResult: 'unconfirmed', message: '本地清理已完成，已按原对话向设备发送 BYE；设备是否执行未确认'
    } } })
  })
  await page.goto('/#/operations/systemInfo', { waitUntil: 'domcontentloaded' })
  const card = page.getByTestId('playback-recovery')
  await expect(card).toContainText('persisted-stream')
  const blocked = card.getByRole('row').filter({ hasText: 'unverified-stream' })
  await expect(blocked).toContainText('暂不能重试')
  await expect(blocked).toContainText('未核实')
  await expect(card.getByRole('row').filter({ hasText: 'persisted-stream' })).toContainText('信令地址匹配')
  // 录像下载与回放都写恢复日志：列表按类型区分。
  await expect(card.getByRole('row').filter({ hasText: 'persisted-stream' })).toContainText('录像下载')
  await expect(blocked).toContainText('回放')
  await expect(card).toContainText('匹配不代表对话可恢复')
  // 受阻原因放在悬停提示里；两条可重试的记录各有一个按钮。
  await expect(card.getByTitle(reasons['unverified-stream'])).toHaveCount(1)
  await expect(card.getByTitle(reasons['shared-stream'])).toHaveCount(1)
  await expect(card.getByRole('button', { name: '重试清理' })).toHaveCount(2)
  expect(retried).toEqual([])
  await card.getByRole('row').filter({ hasText: 'persisted-stream' }).getByRole('button', { name: '重试清理' }).click()
  await expect(page.getByText('本地清理已完成，设备执行结果未确认')).toBeVisible()
  expect(retried).toEqual(['persisted-stream'])
})
