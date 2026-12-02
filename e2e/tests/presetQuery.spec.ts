/**
 * 预置位查询走真实 SIP：此前下发的是厂商私有的 `<PTZCmd Query="PresetList"/>`，
 * 应答从不解析，`data` 恒为空数组 —— 页面上永远看不到预置位。
 * 现在发国标 PresetQuery 并等设备应答。真实后端 + SIP Mock（默认两个预置位）。
 */

import { test, expect, type APIRequestContext, type Page } from '@playwright/test';
import { apiPath } from '../test-helpers/api-path';

/** 前端的 token 在 cookie `gbserver_token`，直接打后端时手动放进 `access-token` 头。 */
async function api(page: Page, request: APIRequestContext) {
  const token = await page.evaluate(() => {
    const m = document.cookie.match(/(?:^|; )gbserver_token=([^;]+)/);
    return m ? decodeURIComponent(m[1]) : '';
  });
  const headers = token ? { 'access-token': token } : {};
  return { get: (url: string) => request.get(apiPath(url), { headers }) };
}

type PresetQueryResponse = {
  code: number;
  msg?: string;
  data?: Array<{ presetId: number; presetName: string }>;
  sipSent?: boolean;
  deviceResult?: { status?: string };
};

test('预置位查询返回模拟设备的预置位，未知设备不发查询', async ({ page, request }) => {
  const mockDeviceId = process.env.E2E_SIP_MOCK_DEVICE_ID;
  test.skip(!mockDeviceId, '未指定 E2E_SIP_MOCK_DEVICE_ID（需要在线的模拟设备）');
  // 先进到应用同源页面：about:blank 上读不了 cookie（SecurityError）
  await page.goto('/', { waitUntil: 'domcontentloaded' });
  const a = await api(page, request);

  const sync = await a.get(`/device/query/devices/${encodeURIComponent(mockDeviceId)}/sync`);
  expect(sync.ok(), '同步 SIP Mock 目录').toBeTruthy();
  const channels = await a.get('/common/channel/list?page=1&count=5&online=true');
  const chBody = (await channels.json()) as {
    data?: { list?: Array<{ deviceId: string; channelId: string }> };
  };
  const channel = chBody.data?.list?.find((c) => c.deviceId === mockDeviceId);
  test.skip(!channel, '模拟设备没有在线通道');

  const started = Date.now();
  const res = await a.get(
    `/front-end/preset/query/${encodeURIComponent(channel.deviceId)}` +
      `/${encodeURIComponent(channel.channelId)}?timeoutSecs=10`
  );
  const body = (await res.json()) as PresetQueryResponse;
  expect(body.code, `预置位查询: ${body.msg ?? ''}`).toBe(0);
  expect(body.sipSent, '查询确实发出去了').toBe(true);
  expect(body.deviceResult?.status, '模拟设备应答了 PresetQuery').toBe('confirmed');
  expect(body.data).toEqual([
    { presetId: 1, presetName: '预置位1' },
    { presetId: 2, presetName: '预置位2' }
  ]);
  // 应答是设备回的，不是等超时兜出来的空列表
  expect(Date.now() - started).toBeLessThan(8_000);

  // 未注册的设备：不发查询、不登记等待项
  const unknown = await a.get(
    `/front-end/preset/query/34020000009999999999/${encodeURIComponent(channel.channelId)}?timeoutSecs=10`
  );
  const unknownBody = (await unknown.json()) as PresetQueryResponse;
  expect(unknownBody.deviceResult?.status).toBe('not_sent');
  expect(unknownBody.sipSent).toBe(false);
  expect(unknownBody.data).toEqual([]);
  expect(Date.now() - started).toBeLessThan(15_000);
});
