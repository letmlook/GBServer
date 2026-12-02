<template>
  <el-dialog :model-value="true" title="设备配置" width="min(620px, 95vw)" @close="emit('close')">
    <p>{{ deviceId }}</p>
    <el-form :model="values" label-width="116px" v-loading="busy">
      <el-form-item label="配置类型">
        <el-select v-model="type" filterable @change="reset">
          <el-option v-for="item in types" :key="item.id" :label="item.name" :value="item.id" />
        </el-select>
      </el-form-item>
      <el-form-item v-for="field in fields" :key="field.key" :label="field.label">
        <el-input v-model="values[field.key]" />
      </el-form-item>
      <template v-if="type === 'custom'">
        <el-form-item label="ConfigType"><el-input v-model="customType" /></el-form-item>
        <el-form-item label="配置字段">
          <el-input v-model="customValues" type="textarea" :rows="4" placeholder="输入 JSON 对象" />
        </el-form-item>
      </template>
      <el-form-item>
        <el-button :disabled="busy" @click="read">查询设备配置</el-button>
        <el-button v-if="fields.length || type === 'custom'" type="primary"
          :disabled="busy || !canSend" @click="send">下发配置</el-button>
      </el-form-item>
    </el-form>
    <p v-if="status" role="status">{{ status }}</p>
    <details v-if="xml"><summary>设备原始应答</summary><pre>{{ xml }}</pre></details>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import {
  deviceResultLabels, readDeviceConfiguration, sendDeviceConfiguration, updateDeviceConfiguration
} from '@/api/deviceControl'

const props = defineProps<{ deviceId: string }>()
const emit = defineEmits<{ close: [] }>()
const types = [
  { id: 'basicParam', name: '基本参数' }, { id: 'videoParamOpt', name: '视频参数' },
  { id: 'svacEncodeConfig', name: 'SVAC 编码' }, { id: 'svacDecodeConfig', name: 'SVAC 解码' },
  { id: 'custom', name: '自定义配置类型' }
]
const editable = {
  basicParam: [
    { key: 'name', label: '设备名称', xmlKey: 'Name' },
    { key: 'expiration', label: '注册有效期（秒）', xmlKey: 'Expiration', positive: true },
    { key: 'heartBeatInterval', label: '心跳间隔（秒）', xmlKey: 'HeartBeatInterval', positive: true },
    { key: 'heartBeatCount', label: '心跳超时次数', xmlKey: 'HeartBeatCount', positive: true }
  ],
  videoParamOpt: [
    { key: 'resolution', label: '分辨率', xmlKey: 'Resolution', positive: false },
    { key: 'downloadSpeed', label: '下载速度', xmlKey: 'DownloadSpeed', positive: false }
  ]
}
const type = ref('basicParam')
const fields = computed(() => editable[type.value as keyof typeof editable] ?? [])
const values = ref<Record<string, string>>({})
const original = ref<Record<string, string>>({})
const customType = ref('')
const customValues = ref('')
const xml = ref('')
const status = ref('')
const busy = ref(false)
const changed = computed(() => Object.fromEntries(fields.value.flatMap(({ key }) => {
  const value = values.value[key]?.trim()
  return value && value !== original.value[key] ? [[key, value]] : []
})))
const canSend = computed(() => type.value === 'custom'
  ? !!customType.value.trim() && !!customValues.value.trim()
  : Object.keys(changed.value).length > 0)

function reset() {
  values.value = {}
  original.value = {}
  xml.value = ''
  status.value = ''
}

async function run(operation: () => Promise<void>) {
  if (busy.value) return
  busy.value = true
  status.value = ''
  try {
    await operation()
  } catch (error) {
    status.value = error instanceof Error ? error.message : '设备配置操作失败'
  } finally {
    busy.value = false
  }
}

function read() {
  return run(async () => {
    const custom = type.value === 'custom'
    const query = custom ? customType.value.trim() : type.value
    if (!query) throw new Error('请输入 ConfigType')
    const { data } = await readDeviceConfiguration(props.deviceId, query, custom)
    xml.value = data?.xml ?? ''
    if (data?.status || !xml.value) throw new Error(data?.message || '设备未返回配置')
    const loaded = Object.fromEntries(fields.value.flatMap(({ key, xmlKey }) =>
      typeof data[xmlKey] === 'string' ? [[key, data[xmlKey]]] : []
    ))
    values.value = { ...loaded }
    original.value = loaded
    status.value = '已收到设备配置'
  })
}

function send() {
  return run(async () => {
    if (!canSend.value) return
    let result
    if (type.value === 'custom') {
      const parsed: unknown = JSON.parse(customValues.value)
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) throw new Error('配置字段须为 JSON 对象')
      result = await updateDeviceConfiguration(props.deviceId, customType.value.trim(), parsed as Record<string, unknown>)
    } else {
      const changes = changed.value
      const invalid = fields.value.find((field) => 'positive' in field && field.positive &&
        changes[field.key] && !/^[1-9]\d*$/.test(changes[field.key]))
      if (invalid) throw new Error(`${invalid.label}须为正整数`)
      result = await sendDeviceConfiguration(props.deviceId, type.value, changes)
    }
    const data = result.data
    const state = data?.deviceResult?.status ?? (data?.sipSent ? 'sent' : 'not_sent')
    const text = deviceResultLabels[state] ?? '设备执行未确认'
    status.value = data?.saved ? `已保存 · ${text}` : text
  })
}
</script>

<style scoped>
pre { white-space: pre-wrap; overflow-wrap: anywhere; max-height: 260px; overflow: auto; }
</style>
