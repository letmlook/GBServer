<template>
  <el-dialog v-model="visible" title="角色管理" width="520px" @open="emit('refresh')">
    <el-form inline @submit.prevent="onAdd">
      <el-form-item>
        <el-input v-model="name" placeholder="角色名称" aria-label="角色名称" />
      </el-form-item>
      <el-form-item>
        <el-button type="primary" native-type="submit" :disabled="!name.trim() || busy" :loading="adding">
          新增角色
        </el-button>
      </el-form-item>
    </el-form>
    <el-table table-layout="auto" :data="roles" v-loading="loading">
      <el-table-column prop="name" label="角色名称" show-overflow-tooltip />
      <el-table-column label="操作" width="100">
        <template #default="{ row }">
          <el-button link type="danger" :disabled="row.id === 1 || busy" @click="onDelete(row.id, row.name)">
            删除
          </el-button>
        </template>
      </el-table-column>
    </el-table>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { ElMessage, ElMessageBox } from 'element-plus'
import { addRole, deleteRole } from '@/api/user'

type Role = { id: number; name: string }

const props = defineProps<{ roles: Role[]; loading: boolean }>()
const visible = defineModel<boolean>({ required: true })
const emit = defineEmits<{ refresh: [] }>()
const name = ref('')
const adding = ref(false)
const deleting = ref(false)
const busy = computed(() => props.loading || adding.value || deleting.value)

async function onAdd() {
  const trimmed = name.value.trim()
  if (!trimmed || busy.value) return
  adding.value = true
  try {
    await addRole(trimmed)
    name.value = ''
    emit('refresh')
  } catch (error) {
    ElMessage.error(error instanceof Error ? error.message : '新增角色失败')
  } finally {
    adding.value = false
  }
}

async function onDelete(id: number, roleName: string) {
  if (busy.value) return
  deleting.value = true
  try {
    const confirmed = await ElMessageBox.confirm(`确认删除角色「${roleName}」？`, '删除角色', {
      type: 'warning'
    }).then(() => true, () => false)
    if (!confirmed) return
    await deleteRole(id)
    emit('refresh')
  } catch (error) {
    ElMessage.error(error instanceof Error ? error.message : '删除角色失败')
  } finally {
    deleting.value = false
  }
}
</script>
