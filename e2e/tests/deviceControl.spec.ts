import { expect, test } from '@playwright/test';

const ONLINE = '34020000001320000001';
const OFFLINE = '34020000001320000002';

test('设备列表独立提供设防和撤防，并展示设备执行结果', async ({ page }) => {
  await page.route('**/device/query/devices*', (route) => route.fulfill({
    status: 200,
    contentType: 'application/json',
    body: JSON.stringify({ code: 0, msg: '成功', data: {
      total: 2,
      list: [
        { deviceId: ONLINE, name: '在线设备', onLine: true, streamMode: 'UDP' },
        { deviceId: OFFLINE, name: '离线设备', onLine: false, streamMode: 'UDP' }
      ]
    } })
  }));

  const commands: string[] = [];
  await page.route('**/device/control/guard?*', (route) => {
    const query = new URL(route.request().url()).searchParams;
    expect(query.get('deviceId')).toBe(ONLINE);
    expect(query.get('waitResult')).toBe('true');
    const command = query.get('guardCmd') ?? '';
    commands.push(command);
    const status = commands.length === 1 ? 'confirmed' : commands.length === 2 ? 'rejected' : 'unconfirmed';
    return route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({ code: 0, msg: '成功', data: {
        deviceId: ONLINE, guardCmd: command, sipSent: true,
        deviceResult: { status, sn: commands.length, resultCode: status === 'rejected' ? 'ERROR' : null }
      } })
    });
  });

  await page.goto('/#/device', { waitUntil: 'domcontentloaded' });
  const onlineRow = page.locator('.el-table__body tr').filter({ hasText: ONLINE });
  const offlineRow = page.locator('.el-table__body tr').filter({ hasText: OFFLINE });
  await expect(onlineRow).toBeVisible();
  await expect(onlineRow.getByRole('button', { name: '设防' })).toBeEnabled();
  await expect(onlineRow.getByRole('button', { name: '撤防' })).toBeEnabled();
  await expect(offlineRow.getByRole('button', { name: '设防' })).toBeDisabled();
  await expect(offlineRow.getByRole('button', { name: '撤防' })).toBeDisabled();

  await onlineRow.getByRole('button', { name: '设防' }).click();
  await expect(page.getByText('设备确认已设防')).toBeVisible();
  await onlineRow.getByRole('button', { name: '撤防' }).click();
  await expect(page.getByText('设备拒绝撤防（ERROR）')).toBeVisible();
  await onlineRow.getByRole('button', { name: '设防' }).click();
  await expect(page.getByText('设防指令已发送，设备执行结果未确认')).toBeVisible();
  expect(commands).toEqual(['SetGuard', 'ResetGuard', 'SetGuard']);
});

test('数字通道展开一级子通道，孤立通道仍可见', async ({ page }) => {
  const parent = '34020000001310001200'
  const child = '34020000001310001201'
  const leaf = '34020000001310001202'
  let childQueries = 0
  const row = (channelId: string, parental: number, parentId?: string) => ({
    channelId, deviceId: ONLINE, name: channelId, parental, parentId
  })
  await page.route('**/device/query/devices*', (route) => route.fulfill({
    json: { code: 0, data: { total: 1, list: [{ name: '数字设备', deviceId: ONLINE, onLine: true }] } }
  }))
  await page.route(`**/device/query/tree/${ONLINE}*`, (route) => route.fulfill({
    json: { code: 0, data: { total: 3, list: [row(parent, 1), row(child, 0, parent), row(leaf, 0, 'not-listed')] } }
  }))
  await page.route(`**/device/query/sub_channels/${ONLINE}/${parent}/channels`, (route) => {
    childQueries++
    return route.fulfill({ json: { code: 0, data: { total: 1, list: [row(child, 0, parent)] } } })
  })

  await page.goto('/#/device')
  await page.getByRole('button', { name: '通道', exact: true }).click()
  const parentRow = page.getByRole('row').filter({ hasText: parent })
  await expect(parentRow).toBeVisible()
  await expect(page.getByRole('row').filter({ hasText: leaf })).toBeVisible()
  const childRow = page.getByRole('row').filter({ hasText: child })
  await expect(childRow).toHaveCount(0)
  await parentRow.getByRole('button', { name: '展开子通道' }).click()
  await expect(childRow).toBeVisible()
  await parentRow.getByRole('button', { name: '收起子通道' }).click()
  await expect(childRow).toHaveCount(0)
  expect(childQueries).toBe(1)
})

for (const failure of [
  { status: 200, message: 'Device is offline' },
  { status: 503, message: '媒体服务暂不可用' }
]) {
  test(`播放失败只提示一次（HTTP ${failure.status}）`, async ({ page }) => {
    const channelId = '34020000001310001290'
    await page.route('**/device/query/devices*', (route) => route.fulfill({
      json: { code: 0, data: { total: 1, list: [{ deviceId: ONLINE, onLine: true }] } }
    }))
    await page.route(`**/device/query/tree/${ONLINE}*`, (route) => route.fulfill({
      json: { code: 0, data: { total: 1, list: [{ channelId, name: '测试通道' }] } }
    }))
    await page.route(`**/play/start/${ONLINE}/${channelId}`, (route) => route.fulfill({
      status: failure.status,
      json: { code: 1, msg: failure.message }
    }))

    await page.goto('/#/device')
    await page.getByRole('button', { name: '通道', exact: true }).click()
    await page.getByRole('row').filter({ hasText: channelId }).getByRole('button', { name: '播放', exact: true }).click()
    const errors = page.locator('.el-message--error').filter({ hasText: failure.message })
    await expect(errors).toHaveText([`播放失败：${failure.message}`])
  })
}
