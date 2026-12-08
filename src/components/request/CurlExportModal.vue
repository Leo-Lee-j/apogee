<script setup lang="ts">
import { computed, ref, shallowRef, watch } from 'vue'
import { normalizeError, type AppError, type RequestSpec } from '@/ipc'
import { buildCurlExport, type CurlShell } from '@/features/curlExport'
import { AppAlert, AppButton, AppModal, AppSelect } from '@/components/ui'

const props = defineProps<{ spec: RequestSpec }>()
defineEmits<{ close: [] }>()
const shell = ref<CurlShell>('powershell')
const copied = ref(false)
const copying = ref(false)
const copyError = shallowRef<AppError | null>(null)
const result = computed(() => {
  try { return { ...buildCurlExport(props.spec, shell.value), error: null } }
  catch (failure) { return { command: '', warnings: [], error: normalizeError(failure) } }
})
const error = computed(() => result.value.error ?? copyError.value)
watch(result, () => { copied.value = false; copyError.value = null })

async function copy() {
  const current = result.value
  if (!current.command || copying.value) return
  copying.value = true
  copyError.value = null
  try {
    await navigator.clipboard.writeText(current.command)
    if (result.value === current) copied.value = true
  } catch {
    if (result.value === current) copyError.value = {
      kind: 'io', message: '复制命令失败', hints: [{ label: '在下方文本框全选并手动复制，或重试' }],
    }
  } finally { copying.value = false }
}
</script>

<template>
  <AppModal :show="true" preset="card" title="导出 cURL" style="width: min(800px, 94vw)" @update:show="!$event && $emit('close')">
    <div class="curl-export">
      <label class="shell-selector">终端
        <AppSelect v-model:value="shell" aria-label="cURL 目标终端" :options="[
          { value: 'powershell', label: 'PowerShell 7.3+' },
          { value: 'posix', label: 'Bash / Git Bash / WSL' },
        ]" />
      </label>
      <p v-if="shell === 'powershell'">请使用 PowerShell 7.3 或更高版本运行；Windows PowerShell 5.1 请改用 Bash 格式，在 Git Bash 或 WSL 中执行。</p>
      <AppAlert v-if="error" type="error" role="alert">
        {{ error.message }}
        <p v-for="hint in error.hints" :key="hint.label">{{ hint.label }}</p>
      </AppAlert>
      <ul v-if="result.warnings.length"><li v-for="warning in result.warnings" :key="warning">{{ warning }}</li></ul>
      <textarea v-if="result.command" class="command a-selectable" aria-label="cURL 命令预览" :value="result.command" readonly spellcheck="false" />
    </div>
    <template #footer>
      <div class="actions">
        <AppButton @click="$emit('close')">关闭</AppButton>
        <AppButton type="primary" :disabled="!result.command || copying" @click="copy">{{ copying ? '复制中…' : copied ? '已复制' : '复制命令' }}</AppButton>
      </div>
    </template>
  </AppModal>
</template>

<style scoped>
.curl-export { display: grid; gap: 12px; }
.shell-selector { display: grid; grid-template-columns: auto minmax(0, 1fr); gap: 12px; align-items: center; }
p, ul { margin: 0; color: var(--a-text-dim); font-size: var(--a-fs-sm); line-height: 1.6; }
ul { padding-left: 20px; }
.command { box-sizing: border-box; width: 100%; height: min(360px, 42vh); min-height: 120px; resize: vertical; padding: 12px; border: 1px solid var(--a-border); border-radius: var(--a-radius-sm); background: var(--a-bg-2); color: var(--a-text); font-family: var(--a-font-mono); font-size: var(--a-fs-sm); line-height: 1.6; white-space: pre; }
.command:focus-visible { outline: 2px solid var(--a-primary); outline-offset: 2px; }
.actions { display: flex; gap: 8px; justify-content: flex-end; }
</style>
