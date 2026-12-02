import { randomUUID, createHash } from 'node:crypto'
import { test, expect } from '@playwright/test'
import { apiPath } from '../test-helpers/api-path'

test('管理员可维护角色，普通用户无法直接增删', async ({ page, context }) => {
  const name = `e2e-role-${randomUUID()}`
  const username = name.slice(0, 28)
  const password = `Test-${randomUUID()}`
  const token = (await context.cookies()).find((cookie) => cookie.name === 'gbserver_token')
  expect(token).toBeDefined()
  const headers = { 'access-token': token!.value }
  let roleId: number | undefined
  let userId: number | undefined

  try {
    await page.goto('/#/user')
    await page.getByRole('button', { name: '角色管理' }).click()
    const dialog = page.getByRole('dialog', { name: '角色管理' })
    const field = dialog.getByPlaceholder('角色名称')
    await field.fill(name)
    await dialog.getByRole('button', { name: '新增角色' }).click()
    const row = dialog.getByRole('row').filter({ hasText: name })
    await expect(row).toBeVisible()

    const roles = await (await page.request.get(apiPath('/role/all'), { headers })).json()
    roleId = roles.data.find((role: { name: string }) => role.name === name).id
    const duplicate = await page.request.post(apiPath('/role/add'), { headers, data: { name } })
    expect(duplicate.status()).toBe(400)
    expect((await page.request.delete(apiPath('/role/delete'), { headers, params: { id: 1 } })).status()).toBe(400)

    const added = await page.request.post(apiPath('/user/add'), {
      headers, params: { username, password, roleId }
    })
    expect((await added.json()).code).toBe(0)
    const users = await (await page.request.get(apiPath('/user/users'), {
      headers, params: { query: username }
    })).json()
    const id: number = users.data.list.find((user: { username: string }) => user.username === username).id
    userId = id
    expect((await page.request.delete(apiPath('/role/delete'), { headers, params: { id: roleId! } })).status()).toBe(400)

    const login = await (await page.request.post(apiPath('/user/login'), {
      params: { username, password: createHash('md5').update(password).digest('hex') }
    })).json()
    expect(login.code).toBe(0)
    const ordinary = { 'access-token': login.data.accessToken }
    expect((await page.request.post(apiPath('/role/add'), {
      headers: ordinary, data: { name: `${username}-denied` }
    })).status()).toBe(403)
    expect((await page.request.delete(apiPath('/role/delete'), {
      headers: ordinary, params: { id: roleId! }
    })).status()).toBe(403)

    expect((await page.request.delete(apiPath('/user/delete'), { headers, params: { id } })).ok()).toBe(true)
    userId = undefined
    await row.getByRole('button', { name: '删除' }).click()
    await page.locator('.el-message-box').getByRole('button', { name: '确定' }).click()
    await expect(row).toHaveCount(0)
    roleId = undefined
  } finally {
    if (userId !== undefined) await page.request.delete(apiPath('/user/delete'), { headers, params: { id: userId } })
    if (roleId !== undefined) await page.request.delete(apiPath('/role/delete'), { headers, params: { id: roleId } })
  }
})
