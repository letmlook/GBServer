<template>
  <el-dialog :model-value="true" title="通道归属异常" width="min(760px, 95vw)" @close="emit('close')">
    <el-tabs v-model="kind" @tab-change="firstPage">
      <el-tab-pane label="区划编码异常" name="civilCode" />
      <el-tab-pane label="父节点异常" name="parent" />
    </el-tabs>
    <el-table table-layout="auto" :data="rows" v-loading="loading" row-key="id">
      <el-table-column prop="channelId" label="通道国标 ID" min-width="185" />
      <el-table-column prop="name" label="通道名称" show-overflow-tooltip />
      <el-table-column :prop="kind === 'civilCode' ? 'civilCode' : 'parentId'" label="当前值" min-width="100" />
      <el-table-column label="操作" width="85">
        <template #default="{ row }">
          <el-button link type="primary" :disabled="saving" @click="repair(row.id, row.channelId, row.deviceId)">修正</el-button>
        </template>
      </el-table-column>
    </el-table>
    <el-pagination v-model:current-page="page" :total="total" :page-size="pageSize"
      layout="total, prev, pager, next" @current-change="load" />
  </el-dialog>
</template>

<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { ElMessage, ElMessageBox } from 'element-plus'
import { getChannelAnomalies, updateChannel, type Channel } from '@/api/channel'
import { queryCatalogRegions, queryDeviceTree } from '@/api/device'

const emit = defineEmits<{ close: []; saved: [] }>()
const kind = ref<'civilCode' | 'parent'>('civilCode')
const page = ref(1)
const pageSize = 20
const total = ref(0)
const rows = ref<Channel[]>([])
const loading = ref(false)
const saving = ref(false)
let requestId = 0

async function load() {
  const id = ++requestId
  loading.value = true
  rows.value = []
  try {
    const { data } = await getChannelAnomalies(kind.value, page.value, pageSize)
    if (id !== requestId) return
    total.value = data?.total ?? 0
    rows.value = data?.list ?? []
  } catch (error) {
    if (id === requestId) ElMessage.error(error instanceof Error ? error.message : '读取异常通道失败')
  } finally {
    if (id === requestId) loading.value = false
  }
}

function firstPage() {
  if (page.value === 1) void load()
  else page.value = 1
}

async function repair(id: number, channelId: string, deviceId?: string) {
  if (saving.value) return
  const civil = kind.value === 'civilCode'
  saving.value = true
  try {
    const result = await ElMessageBox.prompt(
      civil ? '输入 6 位或 8 位行政区划编码' : '输入所属设备、同设备通道或设备上报区域的编码',
      '修正通道归属',
      {
        inputValidator: (value) => {
          const text = (value ?? '').trim()
          if (civil) return /^(\d{6}|\d{8})$/.test(text) || '请输入 6 位或 8 位行政区划编码'
          return (/^(?:\d{2}|\d{4}|\d{6}|\d{8}|\d{20})$/.test(text) && text !== channelId)
            || '请输入与当前通道不同的有效父节点编码'
        }
      }
    ).catch(() => undefined)
    if (!result) return
    const value = result.value.trim()
    if (!civil && value !== deviceId) {
      if (!deviceId) throw new Error('该通道缺少所属设备，无法核对父节点')
      const known = value.length === 20
        ? (await queryDeviceTree(deviceId, {})).data?.list.some((row) => row.channelId === value)
        : (await queryCatalogRegions(deviceId)).data?.some((region) => region.regionId === value)
      if (!known) throw new Error('所属设备中没有该父节点')
    }
    await updateChannel(civil ? { id, civilCode: value } : { id, parentId: value })
    ElMessage.success('已修正通道归属')
    emit('saved')
    firstPage()
  } catch (error) {
    ElMessage.error(error instanceof Error ? error.message : '修正通道归属失败')
  } finally {
    saving.value = false
  }
}

onMounted(load)
</script>
