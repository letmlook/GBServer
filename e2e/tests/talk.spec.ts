/**
 * 语音对讲在界面上的入口：TalkPanel 组件此前没有任何页面挂载它 ——
 * 直播页把对讲移走后没有落到「通道播放」对话框，界面上根本用不了对讲。
 *
 * 真实后端 + SIP Mock：点「对讲」→ 后端向设备发 INVITE、建立音频上行 WebSocket →
 * 页面进入对讲中并开始计上行包数 → 点「结束对讲」→ BYE。
 *
 * 麦克风用**合成的音频流**顶替：这台机器上的无头 Chromium 拿不到采集设备，
 * `getUserMedia` 一直挂起（加 `--use-fake-device-for-media-stream` 也一样）。
 * 替换只发生在采集这一步，后面的重采样、WebSocket 上行、后端转发到设备全部照常。
 * 模拟设备不往平台推对讲音频，ZLM 15 秒后会按媒体超时结束会话，所以整个过程要在
 * 10 秒内完成。
 */

import { test, expect, type APIRequestContext, type Page } from '@playwright/test';
import { apiPath } from '../test-helpers/api-path';

type TalkSession = { deviceId: string; channelId: string; status: string };

/** 前端的 token 在 cookie `gbserver_token`，直接打后端时手动放进 `access-token` 头。 */
async function api(page: Page, request: APIRequestContext) {
  const token = await page.evaluate(() => {
    const m = document.cookie.match(/(?:^|; )gbserver_token=([^;]+)/);
    return m ? decodeURIComponent(m[1]) : '';
  });
  const headers = token ? { 'access-token': token } : {};
  return { get: (url: string) => request.get(apiPath(url), { headers }) };
}

test('通道播放对话框里能开始并结束对讲', async ({ page, request }) => {
  test.setTimeout(90_000);
  const mockDeviceId = process.env.E2E_SIP_MOCK_DEVICE_ID;
  test.skip(!mockDeviceId, '未指定 E2E_SIP_MOCK_DEVICE_ID（需要在线的模拟设备）');
  // 合成麦克风：440Hz 的振荡器接到 MediaStreamDestination，代替真实采集
  await page.addInitScript(() => {
    const original = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices)
    navigator.mediaDevices.getUserMedia = async (constraints) => {
      if (!(constraints as MediaStreamConstraints | undefined)?.audio) {
        return original(constraints as MediaStreamConstraints)
      }
      const ctx = new AudioContext()
      await ctx.resume().catch(() => {})
      const osc = ctx.createOscillator()
      const dest = ctx.createMediaStreamDestination()
      osc.connect(dest)
      osc.start()
      return dest.stream
    }
  })

  // 先进到应用同源页面：about:blank 上读不了 cookie（SecurityError）
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const a = await api(page, request);

  const sync = await a.get(`/device/query/devices/${encodeURIComponent(mockDeviceId)}/sync`);
  expect(sync.ok(), '同步 SIP Mock 目录').toBeTruthy();
  const channels = await a.get('/common/channel/list?page=1&count=5&online=true');
  const chBody = (await channels.json()) as {
    data?: { list?: Array<{ deviceId: string; channelId: string }> };
  };
  const channel = chBody.data?.list?.find((c) => c.deviceId === mockDeviceId);
  test.skip(!channel, '模拟设备没有在线通道');

  const activeTalks = async () => {
    const res = await a.get('/talk/list');
    const body = (await res.json()) as { data?: { list?: TalkSession[] } };
    return (body.data?.list ?? []).filter((s) => s.status !== 'terminated');
  };

  await page.goto('/#/channel', { waitUntil: 'domcontentloaded' });
  await page.waitForLoadState('networkidle', { timeout: 15_000 }).catch(() => {});
  const row = page.getByRole('row').filter({
    has: page.locator('td:nth-child(3)').getByText(channel.channelId, { exact: true })
  });
  await expect(row).toBeVisible({ timeout: 15_000 });
  await row.getByRole('button', { name: '播放' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog).toBeVisible();
  await expect(dialog.locator('.ptz-talk')).toContainText('对讲');

  // 开始：后端 INVITE 设备 → WebSocket 上行 → 假麦克风出包
  const started = page.waitForResponse((r) => r.url().includes(`/talk/start/${channel.deviceId}/`), {
    timeout: 20_000
  });
  await dialog.locator('.ptz-talk').getByRole('button', { name: '对讲' }).click();
  const startBody = await (await started).json();
  expect(startBody.code, `对讲建立失败：${startBody.msg ?? ''}`).toBe(0);
  expect(startBody.data?.status).toBe('active');
  const endButton = dialog.locator('.ptz-talk').getByRole('button', { name: '结束对讲' });
  await expect(endButton).toBeVisible({ timeout: 15_000 });
  await expect
    .poll(async () => (await activeTalks()).some((s) => s.channelId === channel.channelId))
    .toBe(true);
  // 上行真的在发包：提示条里的「发出 N 包」随时间增长
  const hint = dialog.locator('.ptz-talk .talk-panel__hint');
  await expect(hint).toBeVisible({ timeout: 15_000 });
  await expect
    .poll(async () => {
      const text = await hint.textContent();
      return Number(/发出 (\d+) 包/.exec(text ?? '')?.[1] ?? 0);
    }, { timeout: 20_000 })
    .toBeGreaterThan(0);

  // 结束：BYE，会话从列表消失
  const stopped = page.waitForResponse((r) => r.url().includes(`/talk/stop/${channel.deviceId}/`), {
    timeout: 15_000
  });
  await endButton.click();
  expect((await (await stopped).json()).code).toBe(0);
  await expect(dialog.locator('.ptz-talk').getByRole('button', { name: '对讲' })).toBeVisible();
  await expect
    .poll(async () => (await activeTalks()).some((s) => s.channelId === channel.channelId))
    .toBe(false);
});

for (const delay of ['启动响应', '麦克风权限'] as const) {
  test(`关闭对讲弹窗时${delay}尚未返回，仍准确清理会话`, async ({ page }) => {
    const device = '34020000001320000991';
    const channel = '34020000001310000991';
    const callId = 'talk-close-test';
    const stops: Array<string | null> = [];
    let socketConnections = 0;
    let socketClosed = false;
    let releaseStart!: () => void;
    const delayedStart = new Promise<void>((resolve) => { releaseStart = resolve });

    await page.addInitScript(() => {
      const probe = { requested: false, stopped: false };
      const permission = new Promise<MediaStream>((resolve) => {
        window.addEventListener('test:grant-microphone', () => resolve({
          getTracks: () => [{ stop: () => { probe.stopped = true } }]
        } as unknown as MediaStream), { once: true });
      });
      Object.defineProperty(window, 'talkProbe', { value: probe });
      navigator.mediaDevices.getUserMedia = () => {
        probe.requested = true;
        return permission;
      };
    });
    const microphone = () => page.evaluate(() => Reflect.get(window, 'talkProbe') as {
      requested: boolean; stopped: boolean;
    });
    await page.route('**/user/userInfo', (route) => route.fulfill({
      json: { code: 0, msg: '成功', data: { id: 1, username: 'admin' } }
    }));
    await page.route('**/common/channel/list*', (route) => route.fulfill({
      json: { code: 0, msg: '成功', data: { total: 1, list: [{
        id: 991, deviceId: device, channelId: channel, name: '关闭对讲回归通道', status: 'ON'
      }] } }
    }));
    await page.route(`**/play/start/${device}/${channel}`, (route) => route.fulfill({
      json: { code: 0, msg: '成功', data: { app: 'rtp', stream: 'talk-close-test' } }
    }));
    await page.route(`**/play/stop/${device}/${channel}`, (route) => route.fulfill({
      json: { code: 0, msg: '成功', data: null }
    }));
    await page.route(`**/talk/start/${device}/${channel}`, async (route) => {
      if (delay === '启动响应') await delayedStart;
      await route.fulfill({ json: { code: 0, msg: '成功', data: { callId, status: 'active' } } });
    });
    await page.route(`**/talk/stop/${device}/${channel}*`, (route) => {
      stops.push(new URL(route.request().url()).searchParams.get('callId'));
      return route.fulfill({ json: { code: 0, msg: '成功', data: null } });
    });
    await page.routeWebSocket(`**/talk/audio/${device}/${channel}*`, (socket) => {
      socketConnections += 1;
      socket.onClose(() => { socketClosed = true });
    });

    await page.goto('/#/channel', { waitUntil: 'domcontentloaded' });
    const row = page.getByRole('row', { name: /关闭对讲回归通道/ });
    await row.getByRole('button', { name: '播放' }).click();
    const dialog = page.getByRole('dialog', { name: /关闭对讲回归通道/ });
    const requested = page.waitForRequest((request) => request.url().includes(`/talk/start/${device}/${channel}`));
    await dialog.getByRole('button', { name: '对讲', exact: true }).click();
    await requested;
    if (delay === '麦克风权限') {
      await expect.poll(async () => (await microphone()).requested).toBe(true);
    }
    await dialog.getByRole('button', { name: '关闭此对话框' }).click();
    await expect(dialog).toBeHidden();
    releaseStart();
    await expect.poll(() => stops).toEqual([callId]);

    if (delay === '启动响应') {
      expect(socketConnections).toBe(0);
      expect((await microphone()).requested).toBe(false);
    } else {
      await expect.poll(() => socketClosed).toBe(true);
      await page.evaluate(() => window.dispatchEvent(new Event('test:grant-microphone')));
      await expect.poll(async () => (await microphone()).stopped).toBe(true);
      expect(stops).toEqual([callId]);
    }
    await expect(page.getByText('对讲已开始，请对着麦克风说话')).toHaveCount(0);
  });
}
