<template>
  <section aria-label="云台扩展">
    <el-tabs v-model="tab">
      <el-tab-pane label="预置位" name="preset" />
      <el-tab-pane label="巡航" name="tour" />
      <el-tab-pane label="扫描" name="scan" />
      <el-tab-pane label="看守位" name="home" />
    </el-tabs>
    <el-form inline>
      <el-form-item v-if="tab !== 'scan'" label="预置位编号">
        <el-input-number v-model="preset" :min="1" :max="255" />
      </el-form-item>
      <el-form-item v-if="tab === 'tour' || tab === 'scan'" :label="tab === 'tour' ? '巡航编号' : '扫描编号'">
        <el-input-number v-model="sequence" :min="1" :max="255" />
      </el-form-item>
      <el-form-item v-if="tab === 'tour' || tab === 'scan'" label="速度">
        <el-input-number v-model="speed" :min="1" :max="255" />
      </el-form-item>
      <el-form-item v-if="tab === 'tour' || tab === 'home'" :label="tab === 'tour' ? '停留秒数' : '回归秒数'">
        <el-input-number v-model="seconds" :min="1" :max="255" />
      </el-form-item>
      <el-form-item v-if="tab === 'home'" label="启用看守位"><el-switch v-model="home" /></el-form-item>
    </el-form>
    <div class="ptz-action-list">
      <el-button v-for="action in actions[tab]" :key="action.path" :disabled="busy" @click="run(action.path)">
        {{ action.label }}
      </el-button>
    </div>
    <div v-if="tab === 'preset' && presets.length" class="ptz-action-list">
      <el-button v-for="item in presets" :key="item.presetId" link :disabled="busy" @click="preset = item.presetId">
        {{ item.presetId }} · {{ item.presetName || '未命名' }}
      </el-button>
    </div>
    <p v-if="status" role="status">{{ status }}</p>
  </section>
</template>

<script setup lang="ts">
import { ref } from 'vue'
import { ElMessageBox } from 'element-plus'
import { resolveChannelControlId, sendChannelControl, type ChannelControlTarget } from '@/api/channelControl'

const props = defineProps<{ channel: ChannelControlTarget }>()
const tab = ref<'preset' | 'tour' | 'scan' | 'home'>('preset')
const preset = ref(1)
const sequence = ref(1)
const speed = ref(20)
const seconds = ref(10)
const home = ref(true)
const busy = ref(false)
const status = ref('')
const presets = ref<{ presetId: number; presetName: string }[]>([])

const actions = {
  preset: [
    { path: 'preset/query', label: '查询预置位' }, { path: 'preset/add', label: '设置预置位' },
    { path: 'preset/call', label: '调用预置位' }, { path: 'preset/delete', label: '删除预置位' }
  ],
  tour: [
    { path: 'tour/point/add', label: '加入巡航点' }, { path: 'tour/point/delete', label: '移除巡航点' },
    { path: 'tour/speed', label: '设置速度' }, { path: 'tour/time', label: '设置停留时间' },
    { path: 'tour/start', label: '开始巡航' }, { path: 'tour/stop', label: '停止巡航' }
  ],
  scan: [
    { path: 'scan/set/left', label: '设置左边界' }, { path: 'scan/set/right', label: '设置右边界' },
    { path: 'scan/set/speed', label: '设置速度' }, { path: 'scan/start', label: '开始扫描' },
    { path: 'scan/stop', label: '停止扫描' }
  ],
  home: [{ path: 'home_position', label: '下发看守位' }]
}
const states = {
  confirmed: '设备已确认', rejected: '设备拒绝', unconfirmed: '设备执行未确认',
  sent: '已发送，设备执行未确认', not_sent: '命令未发送'
}

function parameters(path: string): Record<string, boolean | number> {
  if (path === 'preset/query') return { wait_result: true }
  if (path === 'home_position') return { enabled: home.value, preset_index: preset.value, reset_time: seconds.value }
  if (path.startsWith('preset/')) return { preset_id: preset.value }
  if (path.startsWith('tour/')) {
    return { standard: true, tour_id: sequence.value, preset_id: preset.value, speed: speed.value, time: seconds.value }
  }
  return { standard: true, scan_id: sequence.value, speed: speed.value }
}

async function run(path: string) {
  if (busy.value) return
  const params = parameters(path)
  const target = props.channel
  busy.value = true
  status.value = ''
  try {
    if (path.endsWith('/delete')) {
      const confirmed = await ElMessageBox.confirm('确认向设备发送删除命令？', '确认删除', {
        type: 'warning'
      }).then(() => true, () => false)
      if (!confirmed) return
    }
    const id = await resolveChannelControlId(target)
    const { data, msg } = await sendChannelControl(id, path, params)
    if (path === 'preset/query') presets.value = data?.presets ?? []
    status.value = states[data?.deviceResult?.status ?? 'not_sent'] ?? msg
  } catch (error) {
    status.value = error instanceof Error ? error.message : '云台操作失败'
  } finally {
    busy.value = false
  }
}
</script>

<style scoped>
.ptz-action-list { display: flex; flex-wrap: wrap; gap: 8px; margin-bottom: 8px; }
.ptz-action-list :deep(.el-button + .el-button) { margin-left: 0; }
</style>
