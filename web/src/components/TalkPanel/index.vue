<template>
  <span class="talk-panel">
    <el-button
      size="small"
      :type="active ? 'danger' : 'primary'"
      :plain="!active"
      :loading="busy"
      :disabled="!deviceId || !channelId"
      @click="toggle"
    >
      {{ active ? '结束对讲' : '对讲' }}
    </el-button>
    <span v-if="active" class="talk-panel__hint">
      发出 {{ stats.packets }} 包 · 收到 {{ stats.received }} 包
      <template v-if="stats.error"> · {{ stats.error }}</template>
    </span>
  </span>
</template>

<script setup lang="ts">
/** 浏览器与平台通过同一个 WebSocket 交换 8 kHz 单声道 PCM。 */
import { computed, onBeforeUnmount, reactive, ref } from 'vue'
import { ElMessage } from 'element-plus'
import { startTalk, stopTalk, talkAudioWsUrl } from '@/api/talk'

const props = defineProps<{ deviceId?: string; channelId?: string }>()

/** 目标采样率：G.711 / PCMA 固定 8kHz */
const TARGET_RATE = 8000
/** 每次通过 WebSocket 发送的样本数（与后端 20ms/160 样本的帧长对齐：2 帧） */
const CHUNK_SAMPLES = 320

const active = ref(false)
const busy = ref(false)
const stats = reactive({ packets: 0, received: 0, error: '' })

let ws: WebSocket | null = null
let stream: MediaStream | null = null
let audioCtx: AudioContext | null = null
let source: MediaStreamAudioSourceNode | null = null
let processor: ScriptProcessorNode | null = null
let lifecycle: AbortController | undefined
let session: { deviceId: string; channelId: string; callId: string } | undefined
let unmounted = false
/** 多相重采样：输入流上的小数游标 + 余量缓冲 */
let resamplePos = 0
let pending = new Int16Array(0)
let nextPlayback = 0

const deviceId = computed(() => props.deviceId ?? '')
const channelId = computed(() => props.channelId ?? '')

/** Float32 [-1,1] → i16，带削波保护 */
function floatToPcm16(input: Float32Array): Int16Array {
  const out = new Int16Array(input.length)
  for (let i = 0; i < input.length; i++) {
    const s = Math.max(-1, Math.min(1, input[i]))
    out[i] = s < 0 ? s * 0x8000 : s * 0x7fff
  }
  return out
}

/**
 * 把任意采样率的 PCM 线性重采样到 8kHz。
 *
 * 用小数游标（而不是"每 ratio 个取一个"）以便正确处理 44100 → 8000 这种
 * 非整数比；剩余不足一个输出点的部分留到下一次调用。
 */
function resampleTo8k(input: Int16Array, inputRate: number): Int16Array {
  if (inputRate === TARGET_RATE) return input
  const ratio = inputRate / TARGET_RATE
  const out: number[] = []
  let pos = resamplePos
  while (pos + 1 < input.length) {
    const i0 = Math.floor(pos)
    const frac = pos - i0
    const v = input[i0] * (1 - frac) + input[i0 + 1] * frac
    out.push(Math.round(v))
    pos += ratio
  }
  resamplePos = pos - input.length
  if (resamplePos < 0) resamplePos = 0
  return Int16Array.from(out)
}

function appendPending(chunk: Int16Array) {
  const merged = new Int16Array(pending.length + chunk.length)
  merged.set(pending, 0)
  merged.set(chunk, pending.length)
  pending = merged
}

function flushPending() {
  while (pending.length >= CHUNK_SAMPLES && ws && ws.readyState === WebSocket.OPEN) {
    const slice = pending.subarray(0, CHUNK_SAMPLES)
    // 复制一份：subarray 是视图，发送后 pending 还会被复用
    const payload = new Int16Array(slice)
    ws.send(payload.buffer)
    stats.packets += 1
    pending = pending.subarray(CHUNK_SAMPLES)
  }
  // 把视图转成独立数组，避免持有整块内存
  if (pending.length && pending.byteOffset !== 0) {
    pending = new Int16Array(pending)
  }
}

function playReceivedPCM(data: ArrayBuffer) {
  const ctx = audioCtx
  if (!ctx || ctx.state === 'closed' || data.byteLength === 0 || data.byteLength % 2 !== 0) return
  const now = ctx.currentTime
  // Keep a small playout buffer and discard excess backlog to bound latency.
  if (nextPlayback > now + 0.2) return
  const samples = new DataView(data)
  const buffer = ctx.createBuffer(1, data.byteLength / 2, TARGET_RATE)
  const channel = buffer.getChannelData(0)
  for (let i = 0; i < channel.length; i++) channel[i] = samples.getInt16(i * 2, true) / 32768
  const audio = ctx.createBufferSource()
  audio.buffer = buffer
  audio.connect(ctx.destination)
  if (nextPlayback < now) nextPlayback = now + 0.04
  audio.start(nextPlayback)
  nextPlayback += buffer.duration
  stats.received += 1
}

function waitForSocket(socket: WebSocket, signal: AbortSignal) {
  return new Promise<void>((resolve, reject) => {
    const finish = (error?: unknown) => {
      window.clearTimeout(timer)
      signal.removeEventListener('abort', abort)
      socket.onopen = socket.onerror = socket.onclose = null
      if (error) reject(error)
      else resolve()
    }
    const abort = () => finish(signal.reason)
    const timer = window.setTimeout(() => finish(new Error('WebSocket 连接超时')), 8000)
    signal.addEventListener('abort', abort, { once: true })
    socket.onopen = () => finish()
    socket.onerror = socket.onclose = () => finish(new Error('WebSocket 连接失败（音频通道未建立）'))
  })
}

async function start() {
  const device = deviceId.value
  const channel = channelId.value
  if (!device || !channel) return
  const controller = new AbortController()
  lifecycle = controller
  const { signal } = controller
  busy.value = true
  Object.assign(stats, { packets: 0, received: 0, error: '' })
  try {
    const context = new AudioContext()
    audioCtx = context
    await context.resume()
    if (signal.aborted) return

    // 即使弹窗关闭也要接收请求结果，才能结束后端可能已建立的对讲。
    const { data } = await startTalk(device, channel)
    if (data?.status !== 'active' || !data.callId) {
      throw new Error(`对讲未建立（status=${data?.status ?? 'unknown'}）`)
    }
    if (signal.aborted) {
      await stopTalk(device, channel, data.callId).catch(() => {})
      return
    }
    session = { deviceId: device, channelId: channel, callId: data.callId }

    const socket = new WebSocket(talkAudioWsUrl(device, channel))
    ws = socket
    socket.binaryType = 'arraybuffer'
    await waitForSocket(socket, signal)
    if (signal.aborted) return
    if (socket.readyState !== WebSocket.OPEN) throw new Error('对讲音频连接已关闭')
    socket.onclose = () => {
      stats.error = '对讲音频连接已关闭'
      void teardown().catch(() => {}).finally(() => {
        if (lifecycle === controller) busy.value = false
      })
    }
    socket.onmessage = (ev) => {
      if (ev.data instanceof ArrayBuffer) {
        playReceivedPCM(ev.data)
      } else if (typeof ev.data === 'string') {
        try {
          const msg = JSON.parse(ev.data) as { error?: string; packets?: number }
          if (msg.error) stats.error = msg.error
          if (typeof msg.packets === 'number') stats.packets = msg.packets
        } catch {
          /* 非 JSON 文本忽略 */
        }
      }
    }

    const captured = await navigator.mediaDevices.getUserMedia({
      audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true }
    })
    if (signal.aborted) {
      captured.getTracks().forEach((track) => track.stop())
      return
    }
    stream = captured
    source = context.createMediaStreamSource(stream)
    // ScriptProcessorNode 无需额外静态资源。
    processor = context.createScriptProcessor(2048, 1, 1)
    resamplePos = 0
    pending = new Int16Array(0)
    processor.onaudioprocess = (ev) => {
      if (!ws || ws.readyState !== WebSocket.OPEN) return
      const input = ev.inputBuffer.getChannelData(0)
      const pcm = floatToPcm16(input)
      const pcm8k = resampleTo8k(pcm, audioCtx?.sampleRate ?? TARGET_RATE)
      if (!pcm8k.length) return
      appendPending(pcm8k)
      flushPending()
    }
    source.connect(processor)
    // 某些浏览器只有在节点连到 destination 时才会驱动 onaudioprocess；
    // 用一个 0 增益节点避免把自己的声音回放出来。
    const mute = context.createGain()
    mute.gain.value = 0
    processor.connect(mute)
    mute.connect(context.destination)

    if (socket.readyState !== WebSocket.OPEN) throw new Error('对讲音频连接已关闭')
    active.value = true
    ElMessage.success('对讲已开始，请对着麦克风说话')
  } catch (e) {
    if (signal.aborted) return
    const msg = e instanceof Error ? e.message : String(e)
    stats.error = msg
    ElMessage.error(`开启对讲失败：${msg}`)
    await teardown().catch(() => {})
  } finally {
    if (lifecycle === controller) busy.value = false
  }
}

async function teardown() {
  lifecycle?.abort()
  const socket = ws
  const context = audioCtx
  const stoppedSession = session
  ws = null
  audioCtx = null
  session = undefined
  active.value = false
  if (socket) {
    socket.onmessage = socket.onclose = null
    if (socket.readyState < WebSocket.CLOSING) socket.close(1000, 'talk stopped')
  }
  try {
    processor?.disconnect()
    source?.disconnect()
  } catch {
    /* 忽略断开异常 */
  }
  processor = null
  source = null
  stream?.getTracks().forEach((t) => t.stop())
  stream = null
  pending = new Int16Array(0)
  resamplePos = 0
  nextPlayback = 0
  await Promise.all([
    context?.state !== 'closed' ? context?.close().catch(() => {}) : undefined,
    stoppedSession && stopTalk(stoppedSession.deviceId, stoppedSession.channelId, stoppedSession.callId)
  ])
}

async function toggle() {
  if (busy.value) return
  if (!active.value) {
    await start()
    return
  }
  busy.value = true
  try {
    await teardown()
    if (!unmounted) ElMessage.info('对讲已结束')
  } catch (e) {
    if (!unmounted) {
      ElMessage.warning(`结束对讲信令失败：${e instanceof Error ? e.message : String(e)}`)
    }
  } finally {
    busy.value = false
  }
}

onBeforeUnmount(() => {
  unmounted = true
  void teardown().catch(() => {})
})
</script>

<style scoped>
.talk-panel {
  display: inline-flex;
  align-items: center;
  gap: 8px;
}
.talk-panel__hint {
  color: var(--el-text-color-secondary);
  font-size: var(--text-sm);
}
</style>
