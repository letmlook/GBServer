/**
 * 分享播放：分享令牌此前只存在进程内存里（重启即失效、多实例各不相认），
 * `share/start` 也从不真正起流（只回一段写死的 JSON），而且没有落地页 ——
 * 接口齐全，功能为零。
 *
 * 真实后端 + SIP Mock + 真实 ZLM：登录态下生成令牌 → **未登录**的新上下文打开落地页
 * → 页面凭令牌起流、播放地址真的能取到字节 → 停止 → 无效令牌被拒绝。
 */

import { test, expect, type APIRequestContext, type Page } from '@playwright/test';
import * as http from 'node:http';
import { apiPath } from '../test-helpers/api-path';

/** 读一个"永不结束"的 HTTP 流的前 N 个字节（直播 FLV 用 `request.get` 会一直等到超时）。 */
function readStreamHead(url: string, bytes = 16, timeoutMs = 5_000): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    const req = http.get(url, (res) => {
      const chunks: Buffer[] = [];
      let total = 0;
      res.on('data', (c: Buffer) => {
        chunks.push(c);
        total += c.length;
        if (total >= bytes) {
          req.destroy();
          resolve(Buffer.concat(chunks).subarray(0, bytes));
        }
      });
      res.on('end', () => resolve(Buffer.concat(chunks).subarray(0, bytes)));
      res.on('error', reject);
    });
    req.setTimeout(timeoutMs, () => {
      req.destroy();
      reject(new Error(`读取 ${url} 超时（未收到数据）`));
    });
    req.on('error', (e) => {
      if ((e as { code?: string }).code === 'ECONNRESET') return; // 主动断开
      reject(e);
    });
  });
}

/** 前端的 token 在 cookie `gbserver_token`，直接打后端时手动放进 `access-token` 头。 */
async function api(page: Page, request: APIRequestContext) {
  const token = await page.evaluate(() => {
    const m = document.cookie.match(/(?:^|; )gbserver_token=([^;]+)/);
    return m ? decodeURIComponent(m[1]) : '';
  });
  const headers = token ? { 'access-token': token } : {};
  return { get: (url: string) => request.get(apiPath(url), { headers }) };
}

test.describe.serial('Share link playback', () => {
  test.describe.configure({ timeout: 120_000 });

  test('分享链接免登录可播、可停，无效令牌被拒绝', async ({ page, request, browser }) => {
    const mockDeviceId = process.env.E2E_SIP_MOCK_DEVICE_ID;
    test.skip(!mockDeviceId, '未指定 E2E_SIP_MOCK_DEVICE_ID（需要在线的模拟设备）');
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

    // 生成令牌（公开端点，登录与否都可以）
    const created = await a.get(
      `/play/share?deviceId=${encodeURIComponent(channel.deviceId)}` +
        `&channelId=${encodeURIComponent(channel.channelId)}&ttl=300`
    );
    const createdBody = (await created.json()) as { code: number; msg?: string; data?: { token?: string } };
    expect(createdBody.code, `生成分享令牌: ${createdBody.msg ?? ''}`).toBe(0);
    const token = createdBody.data?.token;
    expect(token, '返回分享 token').toBeTruthy();

    // 一个**没有登录态**的浏览器上下文
    const context = await browser.newContext({
      baseURL: process.env.E2E_BASE_URL,
      storageState: undefined,
      locale: 'zh-CN'
    });
    try {
      const viewer = await context.newPage();
      const anonymous = await viewer.request.get(apiPath('/common/channel/list?page=1&count=1'));
      expect(anonymous.status(), '这个上下文确实没有登录态').toBe(401);

      const infoed = viewer.waitForResponse(
        (r) => r.url().includes('/play/share/info') && r.url().includes(`token=${token}`),
        { timeout: 15_000 }
      );
      const started = viewer.waitForResponse(
        (r) => r.url().includes('/play/share/start') && r.url().includes(`token=${token}`),
        { timeout: 30_000 }
      );
      await viewer.goto(`/#/share?token=${encodeURIComponent(token!)}`, { waitUntil: 'domcontentloaded' });
      const infoBody = await (await infoed).json();
      expect(infoBody.code, `校验分享令牌: ${infoBody.msg ?? ''}`).toBe(0);
      expect(infoBody.data.channelId).toBe(channel.channelId);
      const startBody = await (await started).json();
      expect(startBody.code, `凭令牌起流: ${startBody.msg ?? ''}`).toBe(0);
      const data = startBody.data;
      expect(data.flvUrl, '分享播放必须给出可用的播放地址').toBeTruthy();
      const head = await readStreamHead(data.flvUrl);
      expect(head.subarray(0, 3).toString('latin1'), `${data.flvUrl} 应返回 FLV 流`).toBe('FLV');

      await expect(viewer.locator('video.share-video')).toBeVisible();
      await expect(viewer.locator('.share-card__title')).toContainText(
        (infoBody.data.channelName as string) || channel.channelId
      );
      await expect(viewer.locator('.share-card__meta').first()).toContainText(channel.channelId);

      // 停止：后端发 BYE、关收流端口
      const stopped = viewer.waitForResponse((r) => r.url().includes('/play/share/stop'), {
        timeout: 15_000
      });
      await viewer.getByRole('button', { name: '停止' }).click();
      expect((await (await stopped).json()).code).toBe(0);

      // 无效令牌：落地页给出明确提示，不发白屏
      await viewer.goto('/#/share?token=share_deadbeef_00000000', { waitUntil: 'domcontentloaded' });
      await expect(viewer.getByText('分享链接无效或已过期')).toBeVisible({ timeout: 15_000 });
      await expect(viewer.locator('video.share-video')).toHaveCount(0);
    } finally {
      await context.close();
    }
  });
});
