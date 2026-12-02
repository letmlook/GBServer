<template>
  <div class="playback-page">
    <el-card class="filter-card">
      <el-form :inline="true">
        <el-form-item label="设备">
          <el-input v-model="form.deviceId" placeholder="国标设备ID" />
        </el-form-item>
        <el-form-item label="通道">
          <el-input v-model="form.channelId" placeholder="国标通道ID" />
        </el-form-item>
        <el-form-item label="时间">
          <!-- 起止日期用日历、时分用下拉（15 分钟档）；v-model 仍落在
               form.startTime / form.endTime 上，检索逻辑不变 -->
          <GbDateTimeRange v-model="timeRange" />
        </el-form-item>
        <el-form-item>
          <el-button type="primary" @click="onQuery">检索</el-button>
        </el-form-item>
      </el-form>
    </el-card>

    <el-row :gutter="12">
      <el-col :xs="24" :md="10">
        <el-card class="result-card" v-loading="loading">
          <template #header>
            <span>录像列表 · 共 {{ records.length }} 条</span>
          </template>
          <el-table table-layout="auto" :data="records" height="500" highlight-current-row @row-click="onSelect">
            <el-table-column prop="startTime" label="开始" min-width="160">
              <template #default="{ row }">
                <span class="mono">{{ row.startTime }}</span>
              </template>
            </el-table-column>
            <el-table-column prop="endTime" label="结束" min-width="160">
              <template #default="{ row }">
                <span class="mono">{{ row.endTime }}</span>
              </template>
            </el-table-column>
            <el-table-column prop="name" label="名称" min-width="120" show-overflow-tooltip />
            <el-table-column v-if="recordSource !== 'zlm_mp4'" label="操作" fixed="right">
              <template #default="{ row }">
                <el-button link type="primary" @click.stop="openDownload(row as RecordItem)">下载</el-button>
              </template>
            </el-table-column>
          </el-table>
        </el-card>
      </el-col>

      <el-col :xs="24" :md="14">
        <el-card class="player-card" v-loading="playerLoading">
          <template #header>
            <div class="player-header">
              <span>{{ currentRecord ? currentRecord.name : '请选择录像片段' }}</span>
              <div v-if="currentStreamId" class="player-controls">
                <el-button-group size="small">
                  <el-button @click="control('pause')">暂停</el-button>
                  <el-button @click="control('resume')">继续</el-button>
                  <el-button @click="control('speed', 0.5)">0.5×</el-button>
                  <el-button @click="control('speed', 1)">1×</el-button>
                  <el-button @click="control('speed', 2)">2×</el-button>
                  <el-button @click="control('speed', 4)">4×</el-button>
                </el-button-group>
                <el-button size="small" type="danger" plain @click="onStop">停止</el-button>
              </div>
            </div>
          </template>

          <div v-if="playUrl" class="player-body">
            <!-- 浏览器不能直接播 RTSP：后端同时给了 hls/flv，这里按同一约定播放 -->
            <video ref="videoRef" controls autoplay class="video" />
            <el-slider
              v-model="seekPos"
              :max="duration ?? 0"
              :disabled="duration === null"
              :show-tooltip="false"
              class="seek"
              @change="onSeek"
            />
            <div class="play-url mono" :title="playUrl">{{ playUrl }}</div>
          </div>
          <el-empty v-else description="从左侧选择录像片段开始回放" />
        </el-card>
      </el-col>
    </el-row>

    <!-- 录像计划的定时截图：按天列出（随「检索」一起刷新，日期可单独改） -->
    <el-card class="snap-card" v-loading="snapLoading">
      <template #header>
        <div class="snap-header">
          <span>定时截图 · {{ snapDate }} 共 {{ snapshots.length }} 张</span>
          <el-date-picker
            v-model="snapDate"
            type="date"
            value-format="YYYY-MM-DD"
            :clearable="false"
            size="small"
            style="width: 150px"
            @change="loadSnapshots"
          />
        </div>
      </template>
      <div v-if="snapChannel" class="snap-sub mono">{{ snapChannel }}</div>
      <el-empty
        v-if="!snapLoading && snapshots.length === 0"
        :image-size="60"
        description="这一天没有定时截图（录像计划需开启「定时截图」）"
      />
      <div v-else class="snap-grid">
        <div v-for="snap in snapshots" :key="snap.url" class="snap-item" @click="openSnap(snap)">
          <img :src="snap.url" :alt="snap.time" loading="lazy" />
          <span class="snap-time mono">{{ snap.time }}</span>
        </div>
      </div>
    </el-card>

    <download-dialog v-if="downloadRecord" :record="downloadRecord" @close="downloadRecord = null" />

    <el-dialog
      v-model="snapPreviewOpen"
      :title="snapPreview ? `${snapDate} ${snapPreview.time}` : ''"
      width="860px"
      @closed="snapPreview = null"
    >
      <img v-if="snapPreview" :src="snapPreview.url" class="snap-preview" :alt="snapPreview.time" />
    </el-dialog>
  </div>
</template>

<script setup lang="ts">
import { computed, nextTick, onActivated, onBeforeUnmount, onDeactivated, reactive, ref } from 'vue'
import { ElMessage } from 'element-plus'
import GbDateTimeRange from '@/components/GbDateTimeRange/index.vue'
import DownloadDialog from './DownloadDialog.vue'
import {
  startPlayback,
  stopPlayback,
  pausePlayback,
  resumePlayback,
  seekPlayback,
  speedPlayback,
  queryGbRecord,
  type RecordItem
} from '@/api/playback'
import { listTimedSnapshots, type TimedSnapshot } from '@/api/live'

const loading = ref(false)
const playerLoading = ref(false)
const records = ref<RecordItem[]>([])
const recordSource = ref<string>()
const downloadRecord = ref<RecordItem | null>(null)
let recordQueryTarget = { deviceId: '', channelId: '' }
const currentRecord = ref<any>(null)
const currentStreamId = ref('')
const activePlayback = ref<{ deviceId: string; channelId: string; streamId: string } | null>(null)
const playUrl = ref('')
const seekPos = ref(0)
const duration = ref<number | null>(null)
const videoRef = ref<HTMLVideoElement>()

// 与实时预览页同一套播放约定：HLS(hls.js) → FLV(flv.js) → 原生
let hlsInstance: any = null
let flvPlayer: any = null
let playIndex = 0
let pageActive = true
let lifecycleGeneration = 0
let stoppingPlayback: Promise<void> | null = null

function destroyPlayers() {
  playIndex++
  try { hlsInstance?.destroy?.() } catch {}
  hlsInstance = null
  try { flvPlayer?.destroy?.() } catch {}
  flvPlayer = null
  const v = videoRef.value
  if (v) {
    v.removeAttribute('src')
    v.load()
  }
}

async function attachVideo(url: string) {
  await nextTick()
  if (!pageActive) return
  const video = videoRef.value
  if (!video || !url) return
  destroyPlayers()
  const seq = playIndex

  // Safari 原生 HLS
  if (video.canPlayType('application/vnd.apple.mpegurl') !== '' && url.includes('.m3u8')) {
    video.src = url
    return
  }
  if (url.includes('.m3u8')) {
    try {
      const Hls = (await import('hls.js')).default
      if (seq !== playIndex || !pageActive) return
      if (Hls.isSupported()) {
        const hls = new Hls({ enableWorker: true })
        hls.loadSource(url)
        hls.attachMedia(video)
        hls.on(Hls.Events.ERROR, (_e: any, data: any) => {
          if (data?.fatal) ElMessage.error(`HLS 播放失败: ${data?.details ?? data?.type ?? 'unknown'}`)
        })
        hlsInstance = hls
        return
      }
    } catch (e: any) {
      ElMessage.warning(`hls.js 不可用: ${e?.message ?? e}`)
    }
  }
  if (url.includes('.flv')) {
    try {
      const flvjs = (await import('flv.js')).default
      if (seq !== playIndex || !pageActive) return
      if (flvjs.isSupported()) {
        const player = flvjs.createPlayer({ type: 'flv', url, isLive: false })
        player.attachMediaElement(video)
        player.load()
        player.play()
        flvPlayer = player
        return
      }
    } catch (e: any) {
      ElMessage.warning(`flv.js 不可用: ${e?.message ?? e}`)
    }
  }
  // 最后兜底：交给浏览器（mp4 等）
  if (seq !== playIndex || !pageActive) return
  video.src = url
}

/** 本地时间的当天 00:00（offsetDays 为负表示往前） */
function dayStart(offsetDays = 0): Date {
  const now = new Date()
  return new Date(now.getFullYear(), now.getMonth(), now.getDate() + offsetDays, 0, 0, 0, 0)
}

const form = reactive({
  deviceId: '',
  channelId: '',
  // 默认时间窗口：最近 7 天（页面进入即可直接检索）。
  // 取「7 天前的 00:00 ~ 今天 24:00」，而不是 now-7d ~ now：时间控件是
  // 15 分钟档的下拉，落在档位上的值才能正确回显（详见组件内注释）。
  startTime: dayStart(-7) as Date | undefined,
  endTime: dayStart(1) as Date | undefined
})

/** GbDateTimeRange 的 v-model 代理：值仍落在 form.startTime / form.endTime 上，
    下面的检索逻辑与序列化（toISOString）都不用改。 */
const timeRange = computed<[Date, Date] | null>({
  get: (): [Date, Date] | null =>
    form.startTime && form.endTime ? [form.startTime, form.endTime] : null,
  set: (v: [Date, Date] | null) => {
    form.startTime = v?.[0]
    form.endTime = v?.[1]
  }
})

async function onQuery() {
  if (!form.deviceId || !form.channelId) {
    ElMessage.warning('请填写设备ID和通道ID')
    return
  }
  const target = { deviceId: form.deviceId, channelId: form.channelId }
  loading.value = true
  try {
    const res = await queryGbRecord({
      ...target,
      startTime: form.startTime?.toISOString(),
      endTime: form.endTime?.toISOString()
    })
    recordQueryTarget = target
    recordSource.value = res.data?.source
    records.value = res.data?.list ?? []
  } catch {
    records.value = []
  } finally {
    loading.value = false
  }
  // 截图卡片跟着检索刷新，日期用自己的（默认今天）
  await loadSnapshots()
}

function openDownload(record: RecordItem) {
  if (!record.startTime || !record.endTime) {
    ElMessage.warning('该录像缺少起止时间')
    return
  }
  downloadRecord.value = {
    ...record,
    // RecordInfo.Item.DeviceID can be the channel, so use the successful query target.
    ...recordQueryTarget
  }
}

// ---- 定时截图卡片 ----
const snapLoading = ref(false)
const snapshots = ref<TimedSnapshot[]>([])
const snapDate = ref(localDateText())
const snapChannel = ref('')
const snapPreviewOpen = ref(false)
const snapPreview = ref<TimedSnapshot | null>(null)

/** `YYYY-MM-DD`（本地时间的日历日；缺省今天）—— 与后端截图目录的日期同一口径 */
function localDateText(date?: Date): string {
  const d = date ?? new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`
}

async function loadSnapshots() {
  const { deviceId, channelId } = form
  if (!deviceId || !channelId) {
    snapshots.value = []
    snapChannel.value = ''
    return
  }
  const date = snapDate.value
  snapLoading.value = true
  try {
    const res = await listTimedSnapshots({ deviceId, channelId, date })
    // 请求期间用户可能又改了日期：只认仍然对得上的那一次
    if (snapDate.value !== date) return
    snapshots.value = res.data?.list ?? []
    snapChannel.value = `${deviceId} / ${channelId}`
  } catch {
    if (snapDate.value === date) {
      snapshots.value = []
      snapChannel.value = `${deviceId} / ${channelId}`
    }
  } finally {
    snapLoading.value = false
  }
}

function openSnap(snap: TimedSnapshot) {
  snapPreview.value = snap
  snapPreviewOpen.value = true
}

/** 与后端 SDP 时间解析一致：无时区的日期按 UTC 解释。 */
function playbackDuration(start: unknown, end: unknown): number | null {
  const timestamp = (value: unknown): number => {
    if (typeof value !== 'string' || !value.trim()) return NaN
    const text = value.trim()
    if (/^\d+$/.test(text)) return Number(text) * 1000
    const iso = text.replace(' ', 'T')
    return Date.parse(/(?:Z|[+-]\d\d:\d\d)$/i.test(iso) ? iso : `${iso}Z`)
  }
  const seconds = Math.floor((timestamp(end) - timestamp(start)) / 1000)
  return Number.isFinite(seconds) && seconds > 0 ? seconds : null
}

async function onSelect(row: any) {
  if (playerLoading.value) return
  const generation = lifecycleGeneration
  const { deviceId, channelId } = form
  playerLoading.value = true
  try {
    if (activePlayback.value) await stopCurrentPlayback()
    if (!pageActive || generation !== lifecycleGeneration) return
    const res = await startPlayback(deviceId, channelId, {
      startTime: row.startTime,
      endTime: row.endTime
    })
    const data = res.data
    if (!data?.streamId) {
      throw new Error(res.msg || '后端未返回回放流')
    }
    if (!pageActive || generation !== lifecycleGeneration) {
      await stopPlayback(deviceId, channelId, data.streamId).catch(() => {
        ElMessage.warning('离开页面后回放停止未确认，请检查设备流状态')
      })
      return
    }
    activePlayback.value = { deviceId, channelId, streamId: data.streamId }
    currentStreamId.value = data.streamId
    // 优先 HLS（浏览器兼容性最好），其次 FLV；RTSP 仅作最后兜底
    const url = data.hls || data.flvUrl || data.playUrl || ''
    if (!url) {
      throw new Error('后端未返回可用的播放地址')
    }
    currentRecord.value = row
    playUrl.value = url
    duration.value = playbackDuration(data.startTime ?? row.startTime, data.endTime ?? row.endTime)
    seekPos.value = 0
    await attachVideo(url)
  } catch (e: any) {
    ElMessage.error(e?.message ?? '回放启动失败')
  } finally {
    playerLoading.value = false
  }
}

async function control(action: 'pause' | 'resume' | 'speed', speed?: number) {
  if (!currentStreamId.value) return
  try {
    if (action === 'pause') await pausePlayback(currentStreamId.value)
    if (action === 'resume') await resumePlayback(currentStreamId.value)
    if (action === 'speed' && speed) await speedPlayback(currentStreamId.value, speed)
    ElMessage.success('已发送')
  } catch (e: any) {
    ElMessage.error(e?.message ?? '操作失败')
  }
}

async function onSeek(value: number | number[]) {
  const v = Array.isArray(value) ? value[0] : value
  if (!currentStreamId.value || duration.value === null) return
  await seekPlayback(currentStreamId.value, v)
}

async function onStop() {
  if (!activePlayback.value || playerLoading.value) return
  playerLoading.value = true
  try {
    await stopCurrentPlayback()
    ElMessage.success('已停止')
  } catch (e: any) {
    ElMessage.error(e?.message ?? '回放停止失败')
  } finally {
    playerLoading.value = false
  }
}

async function stopCurrentPlayback() {
  const session = activePlayback.value
  if (!session) return
  if (!stoppingPlayback) {
    stoppingPlayback = stopPlayback(session.deviceId, session.channelId, session.streamId)
      .then(() => {
        if (activePlayback.value !== session) return
        activePlayback.value = null
        currentStreamId.value = ''
        playUrl.value = ''
        currentRecord.value = null
        destroyPlayers()
      })
      .finally(() => { stoppingPlayback = null })
  }
  await stoppingPlayback
}

function leavePlaybackPage() {
  downloadRecord.value = null
  if (!pageActive) return
  pageActive = false
  lifecycleGeneration++
  destroyPlayers()
  void stopCurrentPlayback().catch(() => {
    ElMessage.warning('离开页面后回放停止未确认，请检查设备流状态')
  })
}

onActivated(() => { pageActive = true })
onDeactivated(leavePlaybackPage)
onBeforeUnmount(leavePlaybackPage)
</script>

<style scoped>
.playback-page { padding: 16px; }
.filter-card { margin-bottom: 12px; }
.result-card { min-height: 540px; }
.player-card { min-height: 540px; }
.player-header { display: flex; justify-content: space-between; align-items: center; }
.player-controls { display: flex; gap: 8px; }
.player-body { padding: 12px; }
.video { width: 100%; aspect-ratio: 16/9; background: #000; border-radius: 6px; }
.seek { margin-top: 8px; }
.play-url { margin-top: 6px; color: var(--el-text-color-secondary); font-size: var(--text-sm); word-break: break-all; }
.mono { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: var(--text-sm); }
.snap-card { margin-top: 12px; }
.snap-header { display: flex; justify-content: space-between; align-items: center; }
.snap-sub { color: var(--el-text-color-secondary); margin-bottom: 8px; }
.snap-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(160px, 1fr)); gap: 10px; max-height: 420px; overflow-y: auto; }
.snap-item { cursor: zoom-in; border: 1px solid var(--el-border-color-lighter); border-radius: 6px; overflow: hidden; background: #000; }
.snap-item img { display: block; width: 100%; aspect-ratio: 16/9; object-fit: contain; }
.snap-time { display: block; padding: 2px 6px; background: var(--el-fill-color-light); color: var(--el-text-color-regular); text-align: center; }
.snap-preview { display: block; width: 100%; aspect-ratio: 16/9; object-fit: contain; background: #000; }
</style>
