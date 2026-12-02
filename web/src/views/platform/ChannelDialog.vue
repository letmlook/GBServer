<template>
  <el-dialog v-model="visible" title="目录与通道" width="min(900px, 95vw)" @open="reset">
    <el-tabs v-model="tab" @tab-change="search">
      <el-tab-pane label="已共享通道" name="true" />
      <el-tab-pane label="可分配通道" name="false" />
      <el-tab-pane label="目录维护" name="catalog" />
    </el-tabs>
    <catalog-panel v-if="tab === 'catalog'" :platform-id="platformId" />
    <template v-else>
      <el-form inline @submit.prevent="search">
        <el-form-item>
          <el-input v-model="keyword" placeholder="通道名称或国标 ID" clearable @clear="search" />
        </el-form-item>
        <el-form-item><el-button native-type="submit">查询</el-button></el-form-item>
      </el-form>
      <el-table table-layout="auto" :data="rows" v-loading="loading" row-key="deviceChannelId">
        <el-table-column prop="gbId" label="通道国标 ID" min-width="200" />
        <el-table-column prop="gbName" label="通道名称" show-overflow-tooltip />
        <el-table-column v-if="isShared" prop="customName" label="自定义名称" show-overflow-tooltip />
        <el-table-column v-if="isShared" prop="customDeviceId" label="对上级通道国标 ID" min-width="200" />
        <el-table-column label="操作" min-width="160">
          <template #default="{ row }">
            <template v-if="isShared">
              <el-button link type="primary" :disabled="busy" @click="edit(row.id, row.customName, row.customDeviceId)">自定义</el-button>
              <el-button link type="primary" :disabled="busy || !row.gbId" @click="push(row.customDeviceId || row.gbId)">推送</el-button>
            </template>
            <el-button link :type="isShared ? 'danger' : 'primary'" :disabled="busy"
              @click="changeChannel(row.deviceChannelId, row.gbName || row.gbId)">
              {{ isShared ? '取消共享' : '共享' }}
            </el-button>
          </template>
        </el-table-column>
      </el-table>
      <el-pagination v-model:current-page="page" :page-size="pageSize" :total="total"
        layout="total, prev, pager, next" @current-change="load" />
    </template>
    <template #footer>
      <el-button v-if="tab !== 'catalog'" :disabled="busy" @click="changeDevice">{{ isShared ? '按设备取消共享' : '共享整台设备' }}</el-button>
      <el-button @click="visible = false">关闭</el-button>
    </template>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { ElMessage, ElMessageBox } from 'element-plus'
import CatalogPanel from './CatalogPanel.vue'
import {
  getPlatformChannels,
  pushPlatformChannel,
  setPlatformChannelShared,
  setPlatformDeviceShared,
  updatePlatformChannel,
  type SharedPlatformChannel
} from '@/api/platform'

const props = defineProps<{ platformId: number }>()
const visible = defineModel<boolean>({ required: true })
const emit = defineEmits<{ changed: [] }>()
const tab = ref<'true' | 'false' | 'catalog'>('true')
const isShared = computed(() => tab.value === 'true')
const page = ref(1)
const pageSize = 20
const total = ref(0)
const rows = ref<SharedPlatformChannel[]>([])
const keyword = ref('')
const loading = ref(false)
const busy = ref(false)
let loadId = 0

async function load() {
  const id = ++loadId
  if (tab.value === 'catalog') {
    loading.value = false
    return
  }
  loading.value = true
  try {
    const { data } = await getPlatformChannels({
      platformId: props.platformId, hasShare: tab.value, page: page.value,
      count: pageSize, query: keyword.value.trim() || undefined
    })
    if (id !== loadId) return
    rows.value = data?.list ?? []
    total.value = data?.total ?? 0
  } catch (error) {
    if (id !== loadId) return
    rows.value = []
    total.value = 0
    showError(error)
  } finally {
    if (id === loadId) loading.value = false
  }
}

function search() {
  rows.value = []
  if (page.value === 1) void load()
  else page.value = 1
}

function reset() {
  tab.value = 'true'
  keyword.value = ''
  search()
}

function showError(error: unknown) {
  ElMessage.error(error instanceof Error ? error.message : '平台通道操作失败')
}

async function run(action: () => Promise<void>) {
  if (busy.value) return
  busy.value = true
  try {
    await action()
  } catch (error) {
    showError(error)
  } finally {
    busy.value = false
  }
}

async function changeChannel(id: number, name: string) {
  const share = !isShared.value
  await run(async () => {
    if (!share) {
      const confirmed = await ElMessageBox.confirm(`确认取消共享「${name}」？`, '取消共享', {
        type: 'warning'
      }).then(() => true, () => false)
      if (!confirmed) return
    }
    const { data } = await setPlatformChannelShared(props.platformId, id, share)
    if (data?.code) throw new Error(data.message)
    const count = share ? data?.addedCount : data?.removedCount
    if (count) ElMessage.success(`已${share ? '共享' : '取消共享'} ${count} 个通道`)
    else ElMessage.warning('共享状态未发生变化')
    emit('changed')
    search()
  })
}

async function changeDevice() {
  const share = !isShared.value
  await run(async () => {
    const result = await ElMessageBox.prompt(
      share ? '输入要共享全部通道的设备国标 ID' : '输入要取消共享全部通道的设备国标 ID',
      share ? '共享整台设备' : '按设备取消共享',
      { inputPattern: /^\d{20}$/, inputErrorMessage: '请输入 20 位设备国标 ID' }
    ).catch(() => undefined)
    if (!result) return
    const { data } = await setPlatformDeviceShared(props.platformId, result.value, share)
    if (data?.code) throw new Error(data.message)
    const count = share ? data?.addedCount : data?.removedCount
    if (count) ElMessage.success(`已${share ? '共享' : '取消共享'} ${count} 个通道`)
    else ElMessage.warning('共享状态未发生变化')
    emit('changed')
    search()
  })
}

async function edit(id: number, name?: string, deviceId?: string) {
  await run(async () => {
    const customName = await ElMessageBox.prompt('填写共享名称，留空恢复默认', '自定义名称', {
      inputValue: name ?? ''
    }).catch(() => undefined)
    if (!customName) return
    const customDeviceId = await ElMessageBox.prompt('上级平台可按此编码查询目录和点播，留空使用原通道编号', '对上级通道国标 ID', {
      inputValue: deviceId ?? '', inputPattern: /^(\d{20})?$/, inputErrorMessage: '请输入 20 位国标 ID'
    }).catch(() => undefined)
    if (!customDeviceId) return
    const { data } = await updatePlatformChannel({
      id, customName: customName.value.trim(), customDeviceId: customDeviceId.value.trim()
    })
    if (data?.code) throw new Error(data.message)
    await load()
  })
}

async function push(channelId: string) {
  await run(async () => {
    const { data } = await pushPlatformChannel(props.platformId, channelId)
    if (data?.code || data?.errors?.length) throw new Error(data.errors?.join('，') || data.message)
    if (!data?.pushedCount) throw new Error('未发出通道推送')
    ElMessage.success('通道推送请求已发出')
  })
}
</script>
