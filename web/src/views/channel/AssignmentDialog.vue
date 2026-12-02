<template>
  <el-dialog :model-value="true" title="通道归属" width="600px" @close="emit('close')">
    <p>{{ channel.name || channel.channelId }}</p>
    <el-checkbox v-if="channel.deviceId" v-model="wholeDevice" :disabled="saving">应用到整台设备的通道</el-checkbox>
    <el-form label-width="100px" v-loading="loading">
      <el-form-item label="行政区划">
        <el-select v-model="regionCode" placeholder="选择行政区划" filterable>
          <el-option v-for="region in regions" :key="region.code" :value="region.code" :label="region.label" />
        </el-select>
        <div class="assignment-actions">
          <el-button type="primary" :disabled="!regionCode || saving" @click="save('region', 'add')">加入区划</el-button>
          <el-button :disabled="saving" @click="save('region', 'delete')">移出区划</el-button>
        </div>
      </el-form-item>
      <el-form-item label="业务分组">
        <el-select v-model="groupId" placeholder="选择业务分组" filterable>
          <el-option v-for="group in groups" :key="group.id" :value="group.id" :label="group.label" />
        </el-select>
        <div class="assignment-actions">
          <el-button type="primary" :disabled="!groupId || saving" @click="save('group', 'add')">加入分组</el-button>
          <el-button :disabled="saving" @click="save('group', 'delete')">移出分组</el-button>
        </div>
      </el-form-item>
    </el-form>
  </el-dialog>
</template>

<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { ElMessage, ElMessageBox } from 'element-plus'
import { setChannelAssignment, type Channel } from '@/api/channel'
import { getGroupTreeList, getRegionTreeList, type Group, type Region } from '@/api/region'

const props = defineProps<{ channel: Channel & { id: number } }>()
const emit = defineEmits<{ close: []; saved: [] }>()
const regionCode = ref(props.channel.civilCode ?? '')
const groupId = ref<number>()
const regions = ref<{ code: string; label: string }[]>([])
const groups = ref<{ id: number; code: string; label: string }[]>([])
const loading = ref(false)
const saving = ref(false)
const wholeDevice = ref(false)

function flatten<T extends { children?: T[] }>(items: T[]): T[] {
  return items.flatMap((item) => [item, ...flatten(item.children ?? [])])
}

function regionOptions(items: Region[]) {
  const options = new Map<string, string>()
  for (const item of flatten(items)) {
    const code = item.civilCode || item.deviceId
    if (code && !options.has(code)) options.set(code, `${item.name} · ${code}`)
  }
  return Array.from(options, ([code, label]) => ({ code, label }))
}

function groupOptions(items: Group[]) {
  return flatten(items).flatMap((item) => {
    const code = item.businessGroup || item.deviceId
    return item.id && code ? [{ id: item.id, code, label: `${item.name} · ${code}` }] : []
  })
}

onMounted(async () => {
  loading.value = true
  const [regionResult, groupResult] = await Promise.allSettled([getRegionTreeList(), getGroupTreeList()])
  if (regionResult.status === 'fulfilled') regions.value = regionOptions(regionResult.value.data ?? [])
  if (groupResult.status === 'fulfilled') groups.value = groupOptions(groupResult.value.data ?? [])
  loading.value = false
})

async function save(kind: 'group' | 'region', operation: 'add' | 'delete') {
  if (saving.value) return
  const group = groups.value.find((option) => option.id === groupId.value)
  const deviceId = wholeDevice.value ? props.channel.deviceId : undefined
  const data = deviceId ? { device_ids: [deviceId] } : { channel_ids: [props.channel.id] }
  const label = kind === 'region' ? '行政区划' : '业务分组'
  saving.value = true
  try {
    if (operation === 'delete' || deviceId) {
      const scope = deviceId ? `设备 ${deviceId} 的全部通道` : '当前通道'
      const verb = operation === 'delete' ? '移出' : '更新'
      const confirmed = await ElMessageBox.confirm(`确认${verb}${scope}的${label}？`, '确认归属变更', {
        type: 'warning'
      }).then(() => true, () => false)
      if (!confirmed) return
    }
    await setChannelAssignment(kind, operation, {
      ...data,
      civil_code: kind === 'region' && operation === 'add' ? regionCode.value : undefined,
      parent_id: kind === 'group' && operation === 'add' ? group?.id : undefined,
      business_group: kind === 'group' && operation === 'add' ? group?.code : undefined
    })
    if (operation === 'delete' && kind === 'region') regionCode.value = ''
    if (operation === 'delete' && kind === 'group') groupId.value = undefined
    ElMessage.success('已更新通道归属')
    emit('saved')
  } catch (error) {
    ElMessage.error(error instanceof Error ? error.message : '更新通道归属失败')
  } finally {
    saving.value = false
  }
}
</script>

<style scoped>
.assignment-actions { display: flex; margin-top: 8px; }
</style>
