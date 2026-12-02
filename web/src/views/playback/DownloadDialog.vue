<template>
  <el-dialog :model-value="true" title="设备录像下载" width="460px"
    :close-on-click-modal="false" :close-on-press-escape="false" :show-close="false">
    <p>{{ record.name }}</p>
    <p role="status">{{ message }}</p>
    <el-button v-if="pollFailed && canStop" link type="primary" @click="retryProgress">重试查询</el-button>
    <el-progress v-if="progress !== null" :percentage="progress" />
    <template #footer>
      <el-button v-if="canStop" type="danger" plain :loading="stopping" @click="stop">
        取消下载
      </el-button>
      <el-button v-if="ready" type="primary" :loading="saving" @click="save">保存文件</el-button>
      <el-button v-if="!starting && !canStop" @click="emit('close')">关闭</el-button>
    </template>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { ElMessage } from 'element-plus'
import {
  fetchRecordDownloadFile, getRecordDownload, startRecordDownload, stopRecordDownload,
  type RecordDownload, type RecordItem
} from '@/api/playback'

const { record } = defineProps<{ record: RecordItem }>()
const emit = defineEmits<{ close: [] }>()
const starting = ref(true)
const pollFailed = ref(false)
const stopping = ref(false)
const saving = ref(false)
const ready = ref(false)
const ended = ref(false)
const progress = ref<number | null>(null)
const message = ref('正在请求设备录像')
const streamId = ref('')
const canStop = computed(() => !starting.value && !!streamId.value && !ready.value && !ended.value)
let fileName = ''
let timer: ReturnType<typeof setTimeout> | undefined
let transfer: AbortController | undefined
let mounted = true

function errorMessage(error: unknown, fallback: string) {
  return error instanceof Error ? error.message : fallback
}

function update(data: RecordDownload) {
  fileName = data.fileName || fileName
  progress.value = typeof data.progress === 'number'
    ? Math.round(Math.max(0, Math.min(100, data.progress)))
    : null
  if (data.status === 'completed' && data.downloadUrl) {
    ready.value = true
    message.value = '文件已就绪'
  } else if (data.status === 'failed') {
    ended.value = true
    message.value = data.msg || '录像下载失败'
  } else if (data.status === 'completed' || data.status === 'finalizing') {
    message.value = '正在生成文件'
  } else {
    message.value = '正在接收设备录像'
  }
}

function schedulePoll() {
  if (mounted && !stopping.value && !ended.value && !ready.value) timer = setTimeout(poll, 1200)
}

function retryProgress() {
  pollFailed.value = false
  void poll()
}

async function poll() {
  try {
    const { data } = await getRecordDownload(record, streamId.value)
    if (!mounted || stopping.value || ended.value) return
    if (data) update(data)
  } catch (error) {
    if (!mounted || stopping.value || ended.value) return
    message.value = errorMessage(error, '查询下载进度失败')
    if (message.value.includes('下载会话不存在或已结束')) ended.value = true
    else pollFailed.value = true
    return
  }
  schedulePoll()
}

onMounted(async () => {
  try {
    const { data } = await startRecordDownload(record)
    if (!data?.streamId || !data.status) throw new Error(data?.msg || '设备录像下载不可用')
    streamId.value = data.streamId
    if (!mounted) {
      if (data.status !== 'completed' && data.status !== 'failed') {
        await stopRecordDownload(record, data.streamId)
      }
      return
    }
    update(data)
    if (!ready.value && !ended.value) void poll()
  } catch (error) {
    if (mounted) message.value = errorMessage(error, '启动录像下载失败')
  } finally {
    starting.value = false
  }
})

async function stop() {
  if (stopping.value) return
  stopping.value = true
  clearTimeout(timer)
  try {
    await stopRecordDownload(record, streamId.value)
    ended.value = true
    progress.value = null
    message.value = '下载已停止'
  } catch (error) {
    message.value = errorMessage(error, '停止录像下载失败')
  } finally {
    stopping.value = false
    schedulePoll()
  }
}

async function save() {
  if (saving.value) return
  saving.value = true
  const controller = new AbortController()
  transfer = controller
  try {
    const file = await fetchRecordDownloadFile(streamId.value, controller.signal)
    if (!mounted) return
    if (file.type.includes('json')) throw new Error('录像文件不可用')
    const url = URL.createObjectURL(file)
    const link = document.createElement('a')
    link.href = url
    link.download = fileName || '设备录像.mp4'
    link.click()
    setTimeout(() => URL.revokeObjectURL(url), 1000)
  } catch (error) {
    if (mounted) ElMessage.error(errorMessage(error, '保存录像文件失败'))
  } finally {
    saving.value = false
    transfer = undefined
  }
}

onBeforeUnmount(() => {
  mounted = false
  clearTimeout(timer)
  transfer?.abort()
  if (canStop.value && !stopping.value) void stopRecordDownload(record, streamId.value).catch(() => {})
})
</script>
