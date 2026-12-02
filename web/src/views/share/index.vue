<template>
  <div class="share-page" data-share-page="2">
    <div class="share-card">
      <div class="share-card__head">
        <span class="share-card__title">{{ title }}</span>
        <span v-if="info" class="share-card__meta mono">{{ info.deviceId }} / {{ info.channelId }}</span>
      </div>

      <div v-if="state === 'loading'" class="share-card__body share-card__center">
        <el-icon class="is-loading"><Loading /></el-icon>
        <span>正在校验分享链接…</span>
      </div>

      <div v-else-if="state === 'invalid'" class="share-card__body share-card__center">
        <el-empty :image-size="80" :description="error || '分享链接无效或已过期'" />
      </div>

      <div v-else class="share-card__body">
        <video ref="videoRef" controls autoplay muted playsinline class="share-video" />
        <div class="share-card__foot">
          <span class="share-card__meta">链接有效期至 {{ expiresText }}</span>
          <el-button-group size="small">
            <el-button size="small" :loading="starting" @click="restart">重新播放</el-button>
            <el-button size="small" type="danger" plain :disabled="!playing" @click="stop">停止</el-button>
          </el-button-group>
        </div>
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
/**
 * 分享落地页（`/#/share?token=...`）：不登录、不进后台布局，凭分享 token 直接看一路直播。
 *
 * 后端的 `GET /api/play/share/info` / `share/start` / `share/stop` 都是公开端点，
 * 只凭 token 鉴权。播放地址与 `/api/play/start` 同一套（HLS → FLV → 原生）。
 * 离开页面时凭 token 停止播放，给设备发 BYE。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRoute } from 'vue-router'
import { ElMessage } from 'element-plus'
import { Loading } from '@element-plus/icons-vue'
import { getShareInfo, startSharePlay, stopSharePlay, type ShareInfo } from '@/api/share'

const route = useRoute()
/** 当前地址栏里的令牌。hash 路由换 token 时组件不会重新挂载，所以要跟着路由走。 */
const token = computed(() => String(route.query.token ?? ''))

const state = ref<'loading' | 'ready' | 'invalid'>('loading')
const error = ref('')
const info = ref<ShareInfo | null>(null)
const starting = ref(false)
const playing = ref(false)
const videoRef = ref<HTMLVideoElement>()

const title = computed(() => info.value?.channelName || info.value?.channelId || '分享播放')
const expiresText = computed(() => {
  const at = info.value?.expiresAt
  if (!at) return '-'
  const d = new Date(at * 1000)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
})

// 与回放页同一套播放约定：HLS(hls.js) → FLV(flv.js) → 原生
let hls: any = null
let flv: any = null
let playIndex = 0

function destroyPlayers() {
  playIndex++
  try { hls?.destroy?.() } catch {}
  hls = null
  try { flv?.destroy?.() } catch {}
  flv = null
  const v = videoRef.value
  if (v) {
    v.removeAttribute('src')
    v.load()
  }
}

async function attachVideo(url: string) {
  await nextTick()
  const video = videoRef.value
  if (!video || !url) return
  destroyPlayers()
  const seq = playIndex

  if (video.canPlayType('application/vnd.apple.mpegurl') !== '' && url.includes('.m3u8')) {
    video.src = url
    return
  }
  if (url.includes('.m3u8')) {
    try {
      const Hls = (await import('hls.js')).default
      if (seq !== playIndex) return
      if (Hls.isSupported()) {
        const instance = new Hls({ enableWorker: true })
        instance.loadSource(url)
        instance.attachMedia(video)
        instance.on(Hls.Events.ERROR, (_e: any, data: any) => {
          if (data?.fatal) ElMessage.error(`HLS 播放失败: ${data?.details ?? data?.type ?? 'unknown'}`)
        })
        hls = instance
        return
      }
    } catch (e: any) {
      ElMessage.warning(`hls.js 不可用: ${e?.message ?? e}`)
    }
  }
  if (url.includes('.flv')) {
    try {
      const flvjs = (await import('flv.js')).default
      if (seq !== playIndex) return
      if (flvjs.isSupported()) {
        const player = flvjs.createPlayer({ type: 'flv', url, isLive: true })
        player.attachMediaElement(video)
        player.load()
        player.play()
        flv = player
        return
      }
    } catch (e: any) {
      ElMessage.warning(`flv.js 不可用: ${e?.message ?? e}`)
    }
  }
  if (seq !== playIndex) return
  video.src = url
}

async function start() {
  if (!token.value || starting.value) return
  starting.value = true
  try {
    const res = await startSharePlay(token.value)
    const data = res.data
    const url = data?.hls || data?.flvUrl || data?.ws_flv || data?.playUrl || ''
    if (!url) throw new Error(res.msg || '后端未返回可用的播放地址')
    await attachVideo(url)
    playing.value = true
  } catch (e: any) {
    playing.value = false
    ElMessage.error(e?.message ?? '播放启动失败')
  } finally {
    starting.value = false
  }
}

/** 页面上的「停止」：停掉当前令牌发起的播放。 */
async function stop() {
  await stopPlayback(token.value)
}

/** `stopToken` 是**发起这一路播放的令牌**（停止接口只认它）。 */
async function stopPlayback(stopToken: string) {
  destroyPlayers()
  playing.value = false
  if (!stopToken) return
  try {
    await stopSharePlay(stopToken)
  } catch (e: any) {
    ElMessage.warning(e?.message ?? '停止未确认，请稍后检查设备流状态')
  }
}

async function restart() {
  await stop()
  await start()
}

async function load() {
  if (!token.value) {
    error.value = '缺少分享 token'
    state.value = 'invalid'
    return
  }
  state.value = 'loading'
  try {
    const res = await getShareInfo(token.value)
    info.value = res.data
    state.value = 'ready'
    await start()
  } catch (e) {
    // 后端回的是业务错误（令牌无效或过期）时给中文提示，不把接口的原话甩给访客；
    // 连不上服务器（网络层失败）是另一回事，分开说。
    const isBusinessError = e instanceof Error && !('isAxiosError' in e)
    error.value = isBusinessError ? '分享链接无效或已过期' : '无法连接服务器，请稍后重试'
    state.value = 'invalid'
  }
}

onMounted(load)
// 同一个标签页里换了 token：hash 路由不会重新挂载组件，`onMounted` 不会再跑。
// 先用**旧**令牌停掉正在播的那一路（停止接口只认发起它的令牌），再按新令牌校验、起流。
watch(
  () => route.query.token,
  async (_current, previous) => {
    const wasPlaying = playing.value
    destroyPlayers()
    playing.value = false
    if (wasPlaying && previous) {
      await stopSharePlay(String(previous)).catch(() => {})
    }
    await load()
  }
)
onBeforeUnmount(() => {
  const stopToken = token.value
  const wasPlaying = playing.value
  destroyPlayers()
  if (wasPlaying && stopToken) void stopSharePlay(stopToken).catch(() => {})
})
</script>

<style scoped>
.share-page {
  min-height: 100vh;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 24px;
  background: var(--el-bg-color-page);
}
.share-card {
  width: min(960px, 100%);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: 10px;
  background: var(--el-bg-color);
  box-shadow: var(--el-box-shadow-light);
  overflow: hidden;
}
.share-card__head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 12px;
  padding: 12px 16px;
  border-bottom: 1px solid var(--el-border-color-lighter);
}
.share-card__title { font-size: 16px; font-weight: 600; }
.share-card__meta { color: var(--el-text-color-secondary); font-size: var(--text-sm); }
.share-card__body { padding: 12px 16px 16px; }
.share-card__center {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 10px;
  min-height: 240px;
  justify-content: center;
  color: var(--el-text-color-secondary);
}
.share-video { width: 100%; aspect-ratio: 16/9; background: #000; border-radius: 6px; }
.share-card__foot {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 12px;
  margin-top: 10px;
}
.mono { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: var(--text-sm); }
</style>
