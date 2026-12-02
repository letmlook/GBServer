<template>
  <el-dialog :model-value="true" title="设备统计" width="560px" @close="emit('close')">
    <div v-loading="loading">
      <el-descriptions title="注册统计" border :column="2">
        <el-descriptions-item label="今日新增">{{ registration?.todayRegister ?? '—' }}</el-descriptions-item>
        <el-descriptions-item label="设备总数">{{ registration?.totalDevices ?? '—' }}</el-descriptions-item>
        <el-descriptions-item label="在线设备">{{ registration?.activeDevices ?? '—' }}</el-descriptions-item>
        <el-descriptions-item label="离线设备">{{ registration?.inactiveDevices ?? '—' }}</el-descriptions-item>
      </el-descriptions>
      <el-descriptions title="保活统计" border :column="2">
        <el-descriptions-item label="在线率">{{ keepalive ? `${Number(keepalive.onlineRate.toFixed(2))}%` : '—' }}</el-descriptions-item>
        <el-descriptions-item label="在线设备">{{ keepalive?.online ?? '—' }}</el-descriptions-item>
        <el-descriptions-item label="离线设备">{{ keepalive?.offline ?? '—' }}</el-descriptions-item>
      </el-descriptions>
    </div>
  </el-dialog>
</template>

<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { getKeepaliveStatistics, getRegistrationStatistics } from '@/api/deviceControl'

const emit = defineEmits<{ close: [] }>()
const registration = ref<Awaited<ReturnType<typeof getRegistrationStatistics>>['data']>()
const keepalive = ref<Awaited<ReturnType<typeof getKeepaliveStatistics>>['data']>()
const loading = ref(true)

onMounted(async () => {
  const [first, second] = await Promise.allSettled([getRegistrationStatistics(), getKeepaliveStatistics()])
  if (first.status === 'fulfilled') registration.value = first.value.data
  if (second.status === 'fulfilled') keepalive.value = second.value.data
  loading.value = false
})
</script>
