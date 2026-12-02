/**
 * 级联平台页（/#/platform）契约端到端测试。
 *
 * 这一页此前有三个"用户看得见"的硬伤：
 *   1. 前端字段名写成 `serverGbId`（小写 b），而后端要求 `serverGBId`
 *      → 新增平台时国标ID 绑不上、库里写空串（接口还回"成功"，平台实际不可用）；
 *      列表"国标ID"列空白；「注销」按钮被 `if (!row.serverGbId) return` 静默拦掉。
 *   2. `expires` 用 el-input-number 提交 JSON 数字，而后端 DTO 只认字符串
 *      → 反序列化阶段 422，**新增平台直接报错**。
 *   3. 「域名」写的是 `realm`（后端字段是 `serverGBDomain`）、
 *      「注册间隔/心跳间隔/心跳次数」三个输入框是凭空发明的字段（数据库里
 *      没有）→ 填了静默丢弃，重新打开又变回默认值。
 */

import { test, expect, type Page } from '@playwright/test';

// 20 位国标ID：3402000000 + 时间戳后 10 位，保证多次运行不撞
const GB_ID = `3402000000${String(Date.now()).slice(-10)}`;
const DOMAIN = '3402000199';
const NAME = `e2e平台-${Date.now()}`;

async function gotoPlatform(page: Page) {
  await page.goto('/#/platform', { waitUntil: 'domcontentloaded' });
  await page.waitForLoadState('networkidle', { timeout: 15_000 }).catch(() => {});
}

test.describe.serial('Platform page (/platform)', () => {
  test('新增平台：国标ID/国标域/注册周期/心跳周期都真实落库并回显', async ({ page }) => {
    await gotoPlatform(page);

    await page.getByRole('button', { name: '新增平台' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toBeVisible();

    await dialog.getByPlaceholder('上级平台名称').fill(NAME);
    await dialog.getByPlaceholder('20 位国标ID').fill(GB_ID);
    await dialog.getByPlaceholder('如 3402000000（10 位域编码）').fill(DOMAIN);
    await dialog.getByPlaceholder('上级平台 SIP IP').fill('10.99.0.1');

    const [resp] = await Promise.all([
      page.waitForResponse((r) => r.url().includes('/platform/add'), { timeout: 10_000 }),
      dialog.getByRole('button', { name: '保存' }).click()
    ]);
    const body = (await resp.json()) as { code: number };
    expect(body.code, '新增平台不能 422/400').toBe(0);

    const row = page.locator('tr', { hasText: GB_ID }).first();
    await expect(row).toBeVisible({ timeout: 10_000 });
    // 国标ID 必须显示出来（此前读 row.serverGbId → 恒空）
    await expect(row).toContainText(GB_ID);
    await expect(row).toContainText(DOMAIN);
    // 注册周期/心跳周期来自真实的 expires / keepTimeout
    await expect(row).toContainText('3600 s');
    await expect(row).toContainText('60 s');
    await expect(row).toContainText('已启用');
  });

  test('编辑：心跳周期改动会落库', async ({ page }) => {
    await gotoPlatform(page);
    const row = page.locator('tr', { hasText: GB_ID }).first();
    await expect(row).toBeVisible({ timeout: 10_000 });
    await row.getByRole('button', { name: '编辑' }).click();

    const dialog = page.getByRole('dialog');
    await expect(dialog).toBeVisible();
    // 心跳周期用了 el-input-number，没有 placeholder，按 label 定位
    const hbItem = dialog.locator('.el-form-item', { hasText: '心跳周期' }).first();
    await hbItem.locator('input').fill('45');
    await hbItem.locator('input').blur();

    const [resp] = await Promise.all([
      page.waitForResponse((r) => r.url().includes('/platform/update'), { timeout: 10_000 }),
      dialog.getByRole('button', { name: '保存' }).click()
    ]);
    expect(((await resp.json()) as { code: number }).code).toBe(0);

    await expect(page.locator('tr', { hasText: GB_ID }).first()).toContainText('45 s', {
      timeout: 10_000
    });
  });

  test('注销：按 serverGBId 定位并真的置为停用（此前静默 return）', async ({ page }) => {
    await gotoPlatform(page);
    const row = page.locator('tr', { hasText: GB_ID }).first();
    await expect(row).toBeVisible({ timeout: 10_000 });
    await expect(row).toContainText('已启用');

    const [resp] = await Promise.all([
      page.waitForResponse((r) => r.url().includes('/platform/exit/'), { timeout: 10_000 }),
      (async () => {
        await row.getByRole('button', { name: '注销' }).click();
        await page.getByRole('button', { name: '确定' }).click();
      })()
    ]);
    const body = (await resp.json()) as { code: number; data: { exited?: boolean } };
    expect(body.code).toBe(0);
    expect(body.data.exited).toBe(true);

    const after = page.locator('tr', { hasText: GB_ID }).first();
    await expect(after).toContainText('未启用', { timeout: 10_000 });
    await expect(after).toContainText('离线');
  });

  test('删除平台（DELETE /platform/delete）', async ({ page }) => {
    await gotoPlatform(page);
    const row = page.locator('tr', { hasText: GB_ID }).first();
    await expect(row).toBeVisible({ timeout: 10_000 });

    const [resp] = await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/platform/delete') && r.request().method() === 'DELETE',
        { timeout: 10_000 }
      ),
      (async () => {
        await row.getByRole('button', { name: '删除' }).click();
        await page.getByRole('button', { name: '确定' }).click();
      })()
    ]);
    expect(((await resp.json()) as { code: number }).code).toBe(0);
    await expect(page.locator('tr', { hasText: GB_ID })).toHaveCount(0, { timeout: 10_000 });
  });
});

test('在上级平台分配通道后重开可回显，并可取消共享', async ({ page }) => {
  const platform = { id: 912, name: '目录验收平台', serverGBId: '34020000002000000912' }
  const channel = { deviceChannelId: 321, id: 654, gbId: '34020000001310000321', gbName: '共享验收通道' }
  const actions: unknown[] = []
  let shared = false
  await page.route('**/platform/query?*', (route) => route.fulfill({
    json: { code: 0, data: { list: [platform], total: 1 } }
  }))
  await page.route('**/platform/info/912', (route) => route.fulfill({ json: { code: 0, data: platform } }))
  await page.route('**/platform/channel/list?*', (route) => {
    const params = new URL(route.request().url()).searchParams
    expect(params.get('platformId')).toBe('912')
    const list = (params.get('hasShare') === 'true') === shared ? [channel] : []
    return route.fulfill({ json: { code: 0, data: { list, total: list.length } } })
  })
  await page.route(/\/platform\/channel\/(add|remove)$/, (route) => {
    const request = route.request()
    actions.push([request.method(), request.postDataJSON()])
    shared = request.method() === 'POST'
    return route.fulfill({ json: {
      code: 0, data: shared ? { addedCount: 1 } : { removedCount: 1 }
    } })
  })

  await gotoPlatform(page)
  const open = page.getByRole('button', { name: '目录与通道' })
  await open.click()
  const dialog = page.getByRole('dialog', { name: '目录与通道' })
  await dialog.getByRole('tab', { name: '可分配通道' }).click()
  const candidate = dialog.getByRole('row').filter({ hasText: channel.gbName })
  await candidate.getByRole('button', { name: '共享', exact: true }).click()
  await expect(candidate).toHaveCount(0)
  await dialog.getByRole('button', { name: '关闭', exact: true }).click()

  await open.click()
  const assigned = dialog.getByRole('row').filter({ hasText: channel.gbName })
  await expect(assigned).toBeVisible()
  await assigned.getByRole('button', { name: '取消共享' }).click()
  await page.locator('.el-message-box').getByRole('button', { name: '确定' }).click()
  await expect(assigned).toHaveCount(0)
  expect(actions).toEqual([
    ['POST', { platformId: 912, channelIds: ['321'] }],
    ['DELETE', { platformId: 912, channelIds: ['321'] }]
  ])
})

test('平台目录新增与编辑后，从详情接口重新读取', async ({ page }) => {
  const platform = { id: 813, name: '目录维护验收', serverGBId: '34020000002000000813' }
  const expected = { platformId: 813, gbId: '34020000002150000813', name: '新目录', parentId: '0', civilCode: '340200', businessGroup: '' }
  let catalogs: { id: number; name: string; parentId: string; civilCode: string; businessGroup: string }[] = []
  await page.route('**/platform/query?*', (route) => route.fulfill({
    json: { code: 0, data: { list: [platform], total: 1 } }
  }))
  await page.route('**/platform/channel/list?*', (route) => route.fulfill({
    json: { code: 0, data: { list: [], total: 0 } }
  }))
  await page.route('**/platform/info/813', (route) => route.fulfill({
    json: { code: 0, data: { ...platform, catalogs } }
  }))
  await page.route(/\/platform\/catalog\/(add|edit)$/, (route) => {
    const body = route.request().postDataJSON()
    const editing = route.request().url().endsWith('/edit')
    expect(body).toEqual(editing ? { ...expected, id: 712, name: '已更新目录' } : expected)
    catalogs = [{ ...body, id: 712 }]
    return route.fulfill({ json: { code: 0, affected: 1 } })
  })
  await gotoPlatform(page)
  const open = page.getByRole('button', { name: '目录与通道' })
  await open.click()
  const dialog = page.getByRole('dialog', { name: '目录与通道' })
  await dialog.getByRole('tab', { name: '目录维护' }).click()
  await dialog.getByRole('button', { name: '新增目录' }).click()
  const form = page.getByRole('dialog', { name: '新增目录' })
  await form.getByPlaceholder('20 位目录国标编码').fill(expected.gbId)
  await form.getByPlaceholder('目录名称').fill('新目录')
  await form.getByPlaceholder('父节点编码').fill('0')
  await form.getByPlaceholder('行政区划编码').fill('340200')
  await form.getByRole('button', { name: '保存' }).click()
  const saved = dialog.getByRole('row').filter({ hasText: '新目录' })
  await expect(saved).toBeVisible()
  await saved.getByRole('button', { name: '编辑' }).click()
  const edit = page.getByRole('dialog', { name: '编辑目录' })
  await expect(edit.getByPlaceholder('父节点编码')).toHaveValue('0')
  await edit.getByPlaceholder('目录名称').fill('已更新目录')
  await edit.getByRole('button', { name: '保存' }).click()
  await expect(dialog.getByRole('row').filter({ hasText: '已更新目录' })).toBeVisible()
})
