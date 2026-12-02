<template>
  <el-button type="primary" @click="openEditor()">新增目录</el-button>
  <el-table table-layout="auto" :data="catalogs" v-loading="loading" row-key="id">
    <el-table-column prop="gbId" label="目录国标编码" min-width="180" />
    <el-table-column prop="name" label="目录名称" show-overflow-tooltip />
    <el-table-column prop="parentId" label="父节点编码" min-width="160" />
    <el-table-column prop="civilCode" label="行政区划" />
    <el-table-column prop="businessGroup" label="业务分组" show-overflow-tooltip />
    <el-table-column label="操作" width="90">
      <template #default="{ row }">
        <el-button link type="primary" @click="openEditor(row as PlatformCatalog)">编辑</el-button>
      </template>
    </el-table-column>
  </el-table>
  <el-dialog v-model="editing" :title="editId ? '编辑目录' : '新增目录'" width="460px" append-to-body>
    <el-form :model="form" label-width="100px" @submit.prevent="save">
      <el-form-item label="目录国标编码"><el-input v-model="form.gbId" placeholder="20 位目录国标编码" maxlength="20" /></el-form-item>
      <el-form-item label="目录名称"><el-input v-model="form.name" placeholder="目录名称" /></el-form-item>
      <el-form-item label="父节点编码"><el-input v-model="form.parentId" placeholder="父节点编码" /></el-form-item>
      <el-form-item label="行政区划"><el-input v-model="form.civilCode" placeholder="行政区划编码" /></el-form-item>
      <el-form-item label="业务分组"><el-input v-model="form.businessGroup" placeholder="业务分组编码" /></el-form-item>
      <el-form-item>
        <el-button @click="editing = false">取消</el-button>
        <el-button type="primary" native-type="submit" :disabled="!valid" :loading="saving">保存</el-button>
      </el-form-item>
    </el-form>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { ElMessage } from 'element-plus'
import { addPlatformCatalog, editPlatformCatalog, getPlatformOne, type PlatformCatalog } from '@/api/platform'

const props = defineProps<{ platformId: number }>()
const catalogs = ref<PlatformCatalog[]>([])
const loading = ref(false)
const saving = ref(false)
const editing = ref(false)
const editId = ref<number>()
const form = ref({ gbId: '', name: '', parentId: '', civilCode: '', businessGroup: '' })

const valid = computed(() => !!form.value.name.trim() && /^\d{20}$/.test(form.value.gbId.trim()))

async function load() {
  loading.value = true
  try {
    catalogs.value = (await getPlatformOne(props.platformId)).data?.catalogs ?? []
  } catch (error) {
    ElMessage.error(error instanceof Error ? error.message : '读取目录失败')
  } finally {
    loading.value = false
  }
}

function openEditor(row?: PlatformCatalog) {
  editId.value = row?.id
  form.value = {
    gbId: row?.gbId ?? '',
    name: row?.name ?? '',
    parentId: row?.parentId ?? '',
    civilCode: row?.civilCode ?? '',
    businessGroup: row?.businessGroup ?? ''
  }
  editing.value = true
}

async function save() {
  const { gbId, name, parentId, civilCode, businessGroup } = form.value
  if (!valid.value || saving.value) return
  saving.value = true
  try {
    const body = {
      platformId: props.platformId, gbId: gbId.trim(), name: name.trim(), parentId: parentId.trim(),
      civilCode: civilCode.trim(), businessGroup: businessGroup.trim()
    }
    if (editId.value) await editPlatformCatalog({ ...body, id: editId.value })
    else await addPlatformCatalog(body)
    editing.value = false
    await load()
  } catch (error) {
    ElMessage.error(error instanceof Error ? error.message : '保存目录失败')
  } finally {
    saving.value = false
  }
}

onMounted(load)
</script>
