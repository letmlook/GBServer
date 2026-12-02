import { request } from '@/utils/request'
import type { ApiResult } from '@/types/api'
import * as md5ns from 'js-md5'
const md5 = (md5ns as unknown as { default?: (s: string) => string; (s: string): string }).default
  ?? (md5ns as unknown as (s: string) => string)

export interface LoginPayload {
  username: string
  password: string
  /**
   * 「7 天免登录」。后端据此决定 token 有效期：
   * 勾选 → 7 天，不勾 → 普通会话（默认 12 小时）。
   *
   * 这个字段必须传给后端：只把 cookie 写成 7 天而 token 很短的话，
   * cookie 还在但每个请求都 401 —— 表现就是"免登录是假的"。
   */
  remember?: boolean
}

export interface LoginResult {
  id: number
  accessToken: string
  username: string
  serverId: string
}

export interface UserInfoResult {
  id: number
  username: string
  role?: { id: number; name: string; authority?: string }
  pushKey?: string
  createTime?: string
  updateTime?: string
}

export function login(payload: LoginPayload) {
  return request<ApiResult<LoginResult>>({
    url: '/user/login',
    // 必须是 POST：后端该路由只注册了 POST（见 handler 的 `#[utoipa::path(post, ..)]`）。
    // 同时这也是更正确的方式 —— 口令（哪怕是 MD5）不应出现在 URL / 访问日志里。
    method: 'post',
    params: {
      username: payload.username.trim(),
      password: md5(payload.password),
      // query 只能是字符串，后端按 true/1/yes/on 解析
      remember: payload.remember === false ? 'false' : 'true'
    }
  })
}

export function logout() {
  return request<ApiResult>({
    url: '/user/logout',
    method: 'get'
  })
}

export function getUserInfo() {
  return request<ApiResult<UserInfoResult>>({
    method: 'post',
    url: '/user/userInfo'
  })
}

export interface User {
  id?: number
  username: string
  password?: string
  /** 后端返回**嵌套**角色对象，不是扁平的 roleId/roleName */
  role?: { id: number; name: string; authority?: string }
  pushKey?: string
  createTime?: string
  updateTime?: string
}

export interface UserQueryParams {
  page?: number
  count?: number
  query?: string
}

export function getUserList(params: UserQueryParams) {
  return request<ApiResult<{ total: number; list: User[] }>>({
    method: 'get',
    url: '/user/users',
    params
  })
}

/**
 * 更新用户资料（用户名 / 角色）。
 *
 * 后端只更新传入的字段；两者都不传会被拒。
 */
export function updateUser(data: { userId: number | string; username?: string; roleId?: number }) {
  return request<ApiResult>({
    method: 'post',
    url: '/user/update',
    params: data
  })
}

/**
 * 新增用户。
 *
 * 口令**不做** md5：契约是 `add` 收明文、由服务端补 md5 再入库。
 * 后端 `password_secret()` 与登录侧
 * （登录送 `md5(明文)`）用的是同一个秘密值，所以这里必须送明文。
 */
export function addUser(data: { username: string; password: string; roleId: number }) {
  return request<ApiResult>({
    method: 'post',
    url: '/user/add',
    params: data
  })
}

export function deleteUser(id: number | string) {
  return request<ApiResult>({
    method: 'delete',
    url: '/user/delete',
    params: { id }
  })
}

/**
 * 自助改密。
 *
 * `oldPassword` 与登录一样送 `md5(明文)`（早期前端也是这么做的：
 * 改密页先 md5 再发）；`password` 送明文，由服务端统一
 * `md5` 后再做 Argon2id —— 这样改完密码下次登录（送 md5）能对上。
 */
export function changePassword(data: { oldPassword: string; password: string }) {
  return request<ApiResult>({
    method: 'post',
    url: '/user/changePassword',
    params: { oldPassword: md5(data.oldPassword), password: data.password }
  })
}

export function changePasswordForAdmin(data: { userId: number | string; password: string }) {
  return request<ApiResult>({
    method: 'post',
    url: '/user/changePasswordForAdmin',
    params: data
  })
}

export function changePushKey(data: { userId: number | string; pushKey: string }) {
  return request<ApiResult>({
    method: 'post',
    url: '/user/changePushKey',
    params: data
  })
}

export function getRoleAll() {
  return request<ApiResult<{ id: number; name: string }[]>>({
    method: 'get',
    url: '/role/all'
  })
}

export function addRole(name: string) {
  return request<ApiResult<{ id: number; name: string }>>({
    method: 'post',
    url: '/role/add',
    data: { name }
  })
}

export function deleteRole(id: number) {
  return request<ApiResult>({
    method: 'delete',
    url: '/role/delete',
    params: { id }
  })
}
