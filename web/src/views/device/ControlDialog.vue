<template>
  <el-dialog :model-value="true" :title="batch ? '批量控制' : '设备控制'" width="min(660px, 95vw)" @close="emit('close')">
    <p v-if="deviceId">{{ deviceId }}</p>
    <el-form label-width="118px" v-loading="busy" @submit.prevent="submit">
      <el-form-item v-if="batch" label="设备国标 ID">
        <el-input v-model="deviceIds" type="textarea" :rows="3" placeholder="可用换行或逗号分隔" />
      </el-form-item>
      <el-form-item label="控制命令">
        <el-select v-model="action" filterable @change="status = ''">
          <el-option v-for="item in choices" :key="item.id" :label="item.label" :value="item.id" />
        </el-select>
      </el-form-item>
      <el-form-item v-if="needsChannel" label="通道国标 ID"><el-input v-model="channelId" /></el-form-item>
      <el-form-item v-if="action === 'ptz' || action === 'preset'" label="动作">
        <el-select v-model="command">
          <el-option v-for="item in action === 'ptz' ? ptz : presets" :key="item.id" :label="item.label" :value="item.id" />
        </el-select>
      </el-form-item>
      <el-form-item v-if="action === 'ptz'" label="速度"><el-input-number v-model="speed" :min="1" :max="255" /></el-form-item>
      <el-form-item v-if="action === 'preset' || action === 'home_position'" label="预置位编号">
        <el-input-number v-model="presetIndex" :min="1" :max="255" />
      </el-form-item>
      <template v-if="action === 'home_position'">
        <el-form-item label="启用看守位"><el-switch v-model="enabled" /></el-form-item>
        <el-form-item label="回归时间（秒）"><el-input-number v-model="resetTime" :min="1" /></el-form-item>
      </template>
      <template v-if="action.startsWith('drag_zoom/')">
        <el-form-item v-for="field in zoomFields" :key="field.key" :label="field.label">
          <el-input-number v-model="zoom[field.key]" :min="0" />
        </el-form-item>
      </template>
      <el-form-item>
        <el-button native-type="submit" type="primary" :disabled="busy">发送命令</el-button>
      </el-form-item>
    </el-form>
    <p v-if="status" role="status">{{ status }}</p>
    <el-table v-if="results.length" table-layout="auto" :data="results" row-key="device_id">
      <el-table-column prop="device_id" label="设备国标 ID" />
      <el-table-column prop="status" label="执行结果" />
      <el-table-column prop="message" label="详情" show-overflow-tooltip />
    </el-table>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue'
import { ElMessageBox } from 'element-plus'
import { deviceResultLabels, sendBatchControl, sendDeviceControl, type DeviceControlResult } from '@/api/deviceControl'

const props = defineProps<{ deviceId?: string; channel?: string; batch?: boolean }>()
const emit = defineEmits<{ close: [] }>()
const singleChoices = [
  { id: 'reboot', label: '重启设备' }, { id: 'teleboot', label: '远程启动' },
  { id: 'reset_alarm', label: '复位报警', channel: true }, { id: 'i_frame', label: '请求关键帧', channel: true },
  { id: 'ptz', label: '云台控制', channel: true }, { id: 'preset', label: '预置位控制', channel: true },
  { id: 'home_position', label: '看守位', channel: true },
  { id: 'drag_zoom/zoom_in', label: '拉框放大', channel: true }, { id: 'drag_zoom/zoom_out', label: '拉框缩小', channel: true }
]
const batchChoices = [
  { id: 'syncCatalog', label: '同步目录' }, { id: 'queryDeviceInfo', label: '查询设备信息' },
  { id: 'queryDeviceStatus', label: '查询设备状态' }, { id: 'reboot', label: '重启设备' },
  { id: 'ptzStop', label: '停止云台', channel: true }
]
const choices = computed(() => props.batch ? batchChoices : singleChoices)
const action = ref(props.batch ? 'syncCatalog' : props.channel ? 'i_frame' : 'reboot')
const needsChannel = computed(() => !!choices.value.find((item) => item.id === action.value)?.channel)
const ptz = [
  { id: 'UP', label: '向上' }, { id: 'DOWN', label: '向下' }, { id: 'LEFT', label: '向左' },
  { id: 'RIGHT', label: '向右' }, { id: 'ZOOM_IN', label: '放大' }, { id: 'ZOOM_OUT', label: '缩小' }, { id: 'STOP', label: '停止' }
]
const presets = [
  { id: 'SET_PRESET', label: '设置' }, { id: 'GOTO_PRESET', label: '调用' }, { id: 'CLEAR_PRESET', label: '删除' }
]
const deviceIds = ref('')
const channelId = ref(props.channel ?? '')
const command = ref('')
const speed = ref(4)
const presetIndex = ref(1)
const enabled = ref(true)
const resetTime = ref(10)
const zoomFields = [
  { key: 'length', label: '图像长度' }, { key: 'width', label: '图像宽度' },
  { key: 'midPointX', label: '中心 X' }, { key: 'midPointY', label: '中心 Y' },
  { key: 'lengthX', label: '拉框长度' }, { key: 'lengthY', label: '拉框宽度' }
]
const zoom = reactive<Record<string, number>>({})
const busy = ref(false)
const status = ref('')
const results = ref<{ device_id: string; status: string; message?: string }[]>([])
watch(action, (value) => {
  command.value = value === 'ptz' ? 'STOP' : value === 'preset' ? 'GOTO_PRESET' : ''
})

function resultLabel(data: DeviceControlResult | undefined) {
  return deviceResultLabels[data?.deviceResult?.status ?? (data?.sipSent ? 'sent' : 'not_sent')]
}

async function submit() {
  if (busy.value) return
  const target = channelId.value.trim()
  const ids = [...new Set(deviceIds.value.split(/[\s,，]+/).filter(Boolean))]
  const commandPath = action.value
  const mode = command.value
  busy.value = true
  status.value = ''
  results.value = []
  try {
    if (needsChannel.value && !/^\d{20}$/.test(target)) throw new Error('请输入 20 位通道国标 ID')
    if (props.batch && (!ids.length || ids.some((id) => !/^\d{20}$/.test(id)))) {
      throw new Error('请填写有效的设备国标 ID')
    }
    if (['reboot', 'teleboot', 'reset_alarm'].includes(commandPath) || mode === 'CLEAR_PRESET') {
      const confirmed = await ElMessageBox.confirm('确认发送所选控制命令？', '确认下发', {
        type: 'warning'
      }).then(() => true, () => false)
      if (!confirmed) return
    }
    if (props.batch) {
      const { data } = await sendBatchControl(ids, commandPath, needsChannel.value ? target : undefined,
        commandPath === 'ptzStop' || commandPath === 'reboot')
      results.value = (data?.results ?? []).map((item) => ({
        device_id: item.device_id, status: resultLabel(item), message: item.message
      }))
      return
    }
    if (!props.deviceId) return
    const extra = commandPath === 'ptz' ? { command: mode, speed: speed.value }
      : commandPath === 'preset' ? { command: mode, presetIndex: presetIndex.value }
      : commandPath === 'home_position' ? { enabled: enabled.value, resetTime: resetTime.value, presetIndex: presetIndex.value }
      : commandPath.startsWith('drag_zoom/') ? { ...zoom } : {}
    const { data } = await sendDeviceControl(props.deviceId, commandPath, {
      channelId: needsChannel.value ? target : undefined, ...extra
    })
    status.value = resultLabel(data)
  } catch (error) {
    status.value = error instanceof Error ? error.message : '设备控制失败'
  } finally {
    busy.value = false
  }
}
</script>
