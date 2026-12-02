<template>
  <section aria-label="移动位置" class="position-panel">
    <el-form inline @submit.prevent="latest">
      <el-form-item label="设备">
        <el-input v-model="deviceId" placeholder="设备国标 ID" :disabled="loading" @change="reset" />
      </el-form-item>
      <el-form-item>
        <el-button :disabled="!target || loading" native-type="submit">最新位置</el-button>
        <el-button :disabled="!target || loading" @click="realtime">实时查询</el-button>
      </el-form-item>
    </el-form>
    <el-form inline>
      <el-form-item label="轨迹时间">
        <GbDateTimeRange v-model="range" />
      </el-form-item>
      <el-form-item>
        <el-button :disabled="!target || loading" @click="history">查询轨迹</el-button>
      </el-form-item>
    </el-form>
    <el-form inline>
      <el-form-item label="订阅有效期（秒）">
        <el-input-number v-model="expires" :min="1" :max="2147483647" />
      </el-form-item>
      <el-form-item label="上报间隔（秒）">
        <el-input-number v-model="interval" :min="1" :max="2147483647" />
      </el-form-item>
      <el-form-item>
        <el-button :disabled="!target || !expires || !interval || loading" @click="subscribe">保存订阅</el-button>
      </el-form-item>
    </el-form>
    <p v-if="positionMessage" role="status">{{ positionMessage }}</p>
    <p v-if="historyMessage" role="status">{{ historyMessage }}</p>
    <p v-if="subscriptionMessage" role="status">{{ subscriptionMessage }}</p>
  </section>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import GbDateTimeRange from '@/components/GbDateTimeRange/index.vue'
import {
  getLatestPosition, getPositionHistory, getRealtimePosition, subscribePosition,
  type PositionPoint
} from '@/api/position'

const emit = defineEmits<{ points: [points: PositionPoint[]] }>()
const deviceId = ref('')
const target = computed(() => deviceId.value.trim())
const range = ref<[Date, Date] | null>(null)
const expires = ref<number | undefined>(3600)
const interval = ref<number | undefined>(5)
const loading = ref(false)
const positionMessage = ref('')
const historyMessage = ref('')
const subscriptionMessage = ref('')

function reset() {
  positionMessage.value = ''
  historyMessage.value = ''
  subscriptionMessage.value = ''
  emit('points', [])
}

async function run(operation: () => Promise<void>, errorMessage: typeof positionMessage) {
  if (!target.value || loading.value) return
  loading.value = true
  errorMessage.value = ''
  try {
    await operation()
  } catch (error) {
    errorMessage.value = error instanceof Error ? error.message : '位置请求失败'
  } finally {
    loading.value = false
  }
}

function display(point: PositionPoint | null | undefined, label: string) {
  if (!point || point.latitude == null || point.longitude == null) {
    emit('points', [])
    return '暂无位置记录'
  }
  emit('points', [point])
  const time = point.time || point.timestamp
  return `${label} ${point.longitude.toFixed(6)}, ${point.latitude.toFixed(6)}${time ? ` · ${time}` : ''}`
}

function latest() {
  return run(async () => {
    const { data } = await getLatestPosition(target.value)
    positionMessage.value = display(data, '最新位置')
  }, positionMessage)
}

function realtime() {
  return run(async () => {
    const { data } = await getRealtimePosition(target.value)
    const text = display(data?.position, data?.source === 'live' ? '实时位置' : '缓存位置')
    positionMessage.value = data?.message ? `${text} · ${data.message}` : text
  }, positionMessage)
}

function history() {
  return run(async () => {
    const [start, end] = range.value ?? []
    const timestamp = (value?: Date) => {
      if (!value) return undefined
      const pad = (number: number) => String(number).padStart(2, '0')
      return `${value.getFullYear()}-${pad(value.getMonth() + 1)}-${pad(value.getDate())} ` +
        `${pad(value.getHours())}:${pad(value.getMinutes())}:${pad(value.getSeconds())}`
    }
    const { data } = await getPositionHistory(target.value, { start: timestamp(start), end: timestamp(end) })
    const points = (data?.list ?? []).filter((point) => point.longitude != null && point.latitude != null)
    emit('points', points)
    historyMessage.value = points.length ? `${points.length} 个位置点` : '所选时间暂无轨迹'
  }, historyMessage)
}

function subscribe() {
  return run(async () => {
    if (!expires.value || !interval.value) return
    const { data } = await subscribePosition(target.value, { expires: expires.value, interval: interval.value })
    const text = data?.subscribeSent ? '订阅已保存，已发送' : '订阅已保存，发送未确认'
    subscriptionMessage.value = data?.message ? `${text} · ${data.message}` : text
  }, subscriptionMessage)
}
</script>

<style scoped>
.position-panel { margin-bottom: 12px; }
.position-panel p { margin: 0 0 8px; }
</style>
