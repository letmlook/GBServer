/**
 * 录像计划的「定时截图」端到端：开关 → 调度器从真实 ZLM 取帧落盘 → 按天列出 →
 * 回放页浏览与预览。真实后端 + 真实 ZLM（getSnap）+ SIP Mock；没有在线通道时跳过。
 *
 * 这个开关此前只存库、调度器从不读：页面上能开，却永远没有截图。
 * 调度器一分钟一轮，录像起来后的下一轮才取第一帧，这里最多等 90 秒。
 */

import { test, expect, type APIRequestContext, type Page } from '@playwright/test';
import { checkRuntimeHealth, type RuntimeDependency } from '../test-helpers/runtime-health';
import { apiPath } from '../test-helpers/api-path';

type SnapshotListResponse = {
  code: number;
  msg?: string;
  data?: { date: string; list: Array<{ time: string; url: string }> };
};

function dependencies(): RuntimeDependency[] {
  const zlm = new URL(process.env.E2E_ZLM_BASE_URL ?? 'http://127.0.0.1:8080');
  const list: RuntimeDependency[] = [
    {
      name: 'GBServer backend',
      url: process.env.E2E_BACKEND_HEALTH_URL ?? 'http://127.0.0.1:18080/api/health',
      pidFile: process.env.E2E_BACKEND_PID_FILE,
      logFile: process.env.E2E_BACKEND_LOG_FILE
    },
    {
      name: 'ZLM',
      tcp: { host: zlm.hostname, port: Number(zlm.port || (zlm.protocol === 'https:' ? 443 : 80)) },
      pidFile: process.env.E2E_ZLM_PID_FILE,
      logFile: process.env.E2E_ZLM_LOG_FILE
    }
  ];
  if (process.env.E2E_SIP_MOCK_PID_FILE) {
    list.push({
      name: 'SIP Mock',
      pidFile: process.env.E2E_SIP_MOCK_PID_FILE,
      logFile: process.env.E2E_SIP_MOCK_LOG_FILE,
      exitCodeFile: process.env.E2E_SIP_MOCK_EXIT_CODE_FILE
    });
  }
  return list;
}

/** 前端的 token 在 cookie `gbserver_token`，直接打后端时手动放进 `access-token` 头。 */
async function api(page: Page, request: APIRequestContext) {
  const token = await page.evaluate(() => {
    const m = document.cookie.match(/(?:^|; )gbserver_token=([^;]+)/);
    return m ? decodeURIComponent(m[1]) : '';
  });
  const headers = token ? { 'access-token': token } : {};
  return {
    get: (url: string) => request.get(apiPath(url), { headers }),
    post: (url: string, data: unknown) => request.post(apiPath(url), { data, headers }),
    delete: (url: string) => request.delete(apiPath(url), { headers })
  };
}

async function expectApiSuccess(response: Awaited<ReturnType<APIRequestContext['get']>>, action: string) {
  expect(response.ok(), `${action}: HTTP ${response.status()}`).toBeTruthy();
  const body = (await response.json()) as { code: number; msg?: string };
  expect(body.code, `${action}: ${body.msg ?? ''}`).toBe(0);
}

/** `YYYY-MM-DD`（本地时间的日历日）—— 与后端截图目录的日期同一口径 */
function localDateText(date = new Date()): string {
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`;
}

/** 后端返回的图片地址带 `/api` 前缀；同源部署原样可用，dev 环境换成 `/dev-api` 前缀。 */
function imageUrl(url: string): string {
  return process.env.E2E_API_PREFIX === '/api' ? url : apiPath(url.replace(/^\/api/, ''));
}

test.describe.serial('Record plan timed snapshots', () => {
  // 首帧要等调度器的下一轮（60 秒）
  test.describe.configure({ timeout: 240_000 });

  test('开了定时截图的计划产出截图，回放页能按天浏览并预览', async ({ page, request }) => {
    // 先进到应用同源页面：about:blank 上读不了 cookie（SecurityError）
    await page.goto('/', { waitUntil: 'domcontentloaded' })
    const a = await api(page, request);
    const deps = dependencies();
    await checkRuntimeHealth(deps);

    const mockDeviceId = process.env.E2E_SIP_MOCK_DEVICE_ID;
    if (mockDeviceId) {
      const sync = await a.get(`/device/query/devices/${encodeURIComponent(mockDeviceId)}/sync`);
      await expectApiSuccess(sync, '同步 SIP Mock 目录');
      const body = (await sync.json()) as { data?: { syncState?: string; error?: string } };
      expect(body.data?.syncState, `Mock 目录同步失败: ${body.data?.error ?? '无结果'}`).toBe('done');
    }
    const channels = await a.get('/common/channel/list?page=1&count=5&online=true');
    expect(channels.ok(), '在线通道查询失败').toBeTruthy();
    const chBody = (await channels.json()) as {
      code: number;
      data?: { list?: Array<{ id: number; channelId: string; deviceId?: string }> };
    };
    expect(chBody.code, '在线通道查询业务失败').toBe(0);
    const channel = chBody.data?.list?.find((c) => !mockDeviceId || c.deviceId === mockDeviceId);
    if (!channel?.id || !channel.channelId || !channel.deviceId) {
      test.skip(true, '没有在线通道，无法产生定时截图');
      return;
    }
    const { deviceId, channelId } = channel;

    const today = localDateText();
    const listToday = async () => {
      const res = await a.get(
        `/play/snapshot/timed/list?deviceId=${encodeURIComponent(deviceId)}` +
          `&channelId=${encodeURIComponent(channelId)}&date=${today}`
      );
      expect(res.ok(), '截图列表请求失败').toBeTruthy();
      const body = (await res.json()) as SnapshotListResponse;
      expect(body.code, `截图列表业务失败: ${body.msg ?? ''}`).toBe(0);
      return body.data?.list ?? [];
    };
    const known = new Set((await listToday()).map((s) => s.url));

    // 覆盖当前时刻的计划，开了 snap
    const now = new Date();
    const minutes = now.getHours() * 60 + now.getMinutes();
    const start = Math.max(0, minutes - 30);
    const stop = Math.min(1440, start + 180);
    const weekday = now.getDay() === 0 ? 7 : now.getDay(); // ISO：周一=1
    const planName = `e2e-timed-snap-${Date.now()}`;
    const add = await a.post('/record/plan/add', {
      name: planName,
      snap: true,
      planItemList: [{ start, stop, weekDay: weekday }]
    });
    await expectApiSuccess(add, '创建录像计划');
    const q = await a.get('/record/plan/query?page=1&count=50');
    const plans = (await q.json()) as { data?: { list?: Array<{ id: number; name: string }> } };
    const planId = plans.data?.list?.find((p) => p.name === planName)?.id;
    expect(planId, '找不到本次创建的计划').toBeDefined();

    let fresh: { time: string; url: string } | null = null;
    try {
      const link = await a.post('/record/plan/link', { planId, channelIds: [channel.id] });
      await expectApiSuccess(link, '关联录像通道');
      for (let i = 0; i < 45 && !fresh; i++) {
        await new Promise((r) => setTimeout(r, 2000));
        await checkRuntimeHealth(deps);
        fresh = (await listToday()).find((s) => !known.has(s.url)) ?? null;
      }
    } finally {
      const stopPlan = await a.delete(`/record/plan/delete?planId=${planId}`);
      await expectApiSuccess(stopPlan, '停止录像计划');
    }
    expect(fresh, `计划 ${planId}、通道 ${channelId} 在 90 秒内没有产出定时截图`).not.toBeNull();
    console.log(`[timedSnapshot] 本轮截图 ${JSON.stringify(fresh)}`);

    // 列表里的地址能真的取到一张 JPEG
    const origin = new URL(page.url()).origin || apiPath('/').replace(/\/$/, '');
    const image = await page.request.get(new URL(imageUrl(fresh!.url), origin).href);
    expect(image.status(), '读取截图').toBe(200);
    expect(image.headers()['content-type']).toContain('image/jpeg');
    const bytes = await image.body();
    expect(bytes.length).toBeGreaterThan(2);
    expect([...bytes.subarray(0, 2)]).toEqual([0xff, 0xd8]);

    // 回放页：检索后截图卡片列出今天的截图，点开能预览
    await page.goto('/#/playback', { waitUntil: 'domcontentloaded' });
    await page.getByPlaceholder('国标设备ID').fill(deviceId);
    await page.getByPlaceholder('国标通道ID').fill(channelId);
    const listed = page.waitForResponse(
      (r) => r.url().includes('/play/snapshot/timed/list') && r.url().includes(`date=${today}`),
      { timeout: 15_000 }
    );
    await page.getByRole('button', { name: '检索' }).click();
    expect((await listed).ok(), '页面请求截图列表').toBeTruthy();
    const card = page.locator('.snap-card');
    await expect(card).toContainText(`定时截图 · ${today}`);
    const items = card.locator('.snap-item');
    await expect(items.first()).toBeVisible({ timeout: 15_000 });
    const count = await items.count();
    expect(count).toBeGreaterThanOrEqual(1);
    await expect(card.locator('.snap-header')).toContainText(`共 ${count} 张`);
    // 缩略图真的解码出来了（地址带 token，<img> 发不了请求头）
    await expect
      .poll(() => items.first().locator('img').evaluate((el) => (el as HTMLImageElement).naturalWidth), { timeout: 15_000 })
      .toBeGreaterThan(0);

    await items.first().click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toBeVisible();
    await expect(dialog).toContainText(today);
    await expect
      .poll(() => dialog.locator('img.snap-preview').evaluate((el) => (el as HTMLImageElement).naturalWidth), { timeout: 15_000 })
      .toBeGreaterThan(0);
    await page.keyboard.press('Escape');
    await expect(dialog).toBeHidden();

    // 换到肯定没有截图的一天：空状态，不是报错
    const picker = card.locator('.el-date-editor input');
    const emptyDay = page.waitForResponse(
      (r) => r.url().includes('/play/snapshot/timed/list') && r.url().includes('date=2000-01-01'),
      { timeout: 15_000 }
    );
    await picker.fill('2000-01-01');
    await picker.press('Enter');
    expect((await emptyDay).ok(), '页面请求另一天的截图列表').toBeTruthy();
    await expect(card).toContainText('这一天没有定时截图');
    await expect(items).toHaveCount(0);
  });
});
