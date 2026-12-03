<script setup lang="ts">
import { useOAuth2TokenActions } from '@/features/oauth2TokenOperation'
import { computed, defineAsyncComponent, ref, watch } from 'vue'
import { open as openFileDialog } from '@tauri-apps/plugin-dialog'
import { normalizeError, type AuthConfig, type Body, type KeyValue } from '@/ipc'
import { useTabsStore, type Tab } from '@/stores/tabs'
import {
  AppButton,
  AppIcon,
  AppInput,
  AppInputNumber,
  AppRadioGroup,
  AppSelect,
  AppTooltip,
} from '@/components/ui'
import { IconFolderOpen } from '@/components/ui/icons'
import NaiveThemeScope from '@/components/NaiveThemeScope.vue'
import ParameterEditor from './ParameterEditor.vue'
import AuthEditor from './AuthEditor.vue'
import VariableInput from './VariableInput.vue'
import RequestDocumentation from './RequestDocumentation.vue'
import { commonHeadersFor, isKnownOfficialHeader } from '@/features/commonHeaders'
import { buildRequestDocumentation, type RequestDocViewModel } from '@/features/requestDocumentation'
import { booleanSetting, httpVersionSetting, numberSetting, settingBooleanValue } from '@/features/requestSettings'
import { parameterRowsEqual, parseParameterRows, serializeParameterRows, type ParameterParseError } from '@/features/requestParameters'

/**
 * 请求编辑区 —— v0.1 先落地 Params、Headers、Body 三条发送主链。
 *
 * Tab store 使用 shallowRef + markRaw，不允许在这里直接 v-model 修改行对象；
 * 所有编辑都复制数组后通过 tabs.patch 整体替换，保证界面和发送状态同步。
 */
const TABS = ['Params', 'Headers', 'Body', 'Auth', 'Settings'] as const
const JsonBodyEditor = defineAsyncComponent(() => import('./JsonBodyEditor.vue'))
const CookieManager = defineAsyncComponent(() => import('./CookieManager.vue'))
const cookiesOpen = ref(false)
type PanelTab = (typeof TABS)[number]
type RowField = 'params' | 'pathParams' | 'headers'
type BodyType = Body['type']

type BodyOption = { type: BodyType; label: string }
const BODY_TYPES: BodyOption[] = [
  { type: 'none', label: 'none' },
  { type: 'json', label: 'JSON' },
  { type: 'text', label: 'raw' },
  { type: 'formData', label: 'form-data' },
  { type: 'urlEncoded', label: 'x-www-form-urlencoded' },
  { type: 'binary', label: 'binary' },
  { type: 'graphQl', label: 'GraphQL' },
]

interface EditorSection {
  kind: RowField
  label: string
  rows: KeyValue[]
}

const tokenFetcher = useOAuth2TokenActions()
const tabs = useTabsStore()
const tab = computed(() => tabs.active)
const emptyDocumentation: RequestDocViewModel = {
  title: '未命名请求',
  method: 'GET',
  url: '未设置 URL',
  copyUrl: '',
  dirty: false,
  isEmpty: true,
  sections: [],
}
const requestDocumentation = computed(() =>
  tab.value ? buildRequestDocumentation(tab.value) : emptyDocumentation,
)
const current = ref<PanelTab>('Params')
type PanelMode = 'edit' | 'documentation'
const documentationMode = computed<PanelMode>(() => tab.value?.requestViewMode ?? 'edit')
const props = withDefaults(defineProps<{
  showCommonHeaders?: boolean
}>(), {
  showCommonHeaders: false,
})
const emit = defineEmits<{
  'update:showCommonHeaders': [show: boolean]
}>()
const headers = computed<KeyValue[]>(() => tab.value?.headers ?? [])
let editedHeaders = new WeakSet<KeyValue>()
const visibleHeaderIndices = computed(() => headers.value.flatMap((header, index) =>
  props.showCommonHeaders || editedHeaders.has(header) || !isKnownOfficialHeader(header.key) ? [index] : [],
))
const visibleHeaders = computed(() => visibleHeaderIndices.value
  .map((index) => headers.value[index])
  .filter((header): header is KeyValue => header != null))
const commonHeaders = computed(() => commonHeadersFor(headers.value))

function toggleCommonHeaders() {
  if (props.showCommonHeaders) editedHeaders = new WeakSet<KeyValue>()
  emit('update:showCommonHeaders', !props.showCommonHeaders)
}

/** 当前 tab 下需要显示的参数/请求头表格。 */
const editorSections = computed<EditorSection[]>(() => {
  const currentTab = tab.value
  if (!currentTab) return []

  if (current.value === 'Params') {
    const sections: EditorSection[] = []
    if (currentTab.pathParams.length > 0) {
      sections.push({
        kind: 'pathParams',
        label: 'Path 参数',
        rows: currentTab.pathParams,
      })
    }
    sections.push({
      kind: 'params',
      label: 'Query 参数',
      rows: currentTab.params,
    })
    return sections
  }

  if (current.value === 'Headers') {
    return [{
      kind: 'headers',
      label: '请求 Headers',
      rows: visibleHeaders.value,
    }]
  }

  return []
})

const body = computed<Body>(() => tab.value?.body ?? { type: 'none' })
const bodyType = computed(() => body.value.type)
const bodyContent = computed(() => ('content' in body.value ? body.value.content : ''))
const textContentType = computed(() =>
  body.value.type === 'text' ? body.value.contentType : 'text/plain',
)
const bodyPlaceholder = computed(() =>
  bodyType.value === 'json' ? '{\n  "key": "value"\n}' : '输入原始请求体',
)
const auth = computed<AuthConfig>(() => tab.value?.auth ?? { type: 'none' })

/** 捕获渲染时的请求身份；旧 DOM 的 focusout 可能晚于 active Tab 切换。 */
function parameterEditorGuard(id: string, expectedBodyType?: BodyType) {
  return () => tab.value?.id === id && (expectedBodyType == null || tab.value.body.type === expectedBodyType)
}

/** Capture the editor identity before asynchronous preflight; never follow the active tab. */
function authTokenFetcher(currentTab: Tab) {
  return tokenFetcher(
    currentTab.nodeId ?? currentTab.sourceRequestId,
    currentTab.settings,
    parameterEditorGuard(currentTab.id),
    currentTab.id,
    !currentTab.nodeId,
    async () => !currentTab.nodeId || (await tabs.save(currentTab.id)).ok,
    () => currentTab.nodeId ? tabs.tabs.find(item => item.id === currentTab.id)?.persistedAuth : undefined,
  )
}

function onTokenUpdated(value: AuthConfig) {
  const currentTab = tab.value
  if (currentTab?.nodeId) tabs.patch(currentTab.id, { persistedAuth: value })
}

function patchTab(delta: Partial<Tab>) {
  const currentTab = tab.value
  if (!currentTab) return
  tabs.patch(currentTab.id, { ...delta, dirty: true })
}

function rowsFor(kind: RowField): KeyValue[] {
  return tab.value?.[kind] ?? []
}

function patchRows(kind: RowField, rows: KeyValue[]) {
  if (parameterRowsEqual(rowsFor(kind), rows)) return
  const delta: Partial<Tab> = { dirty: true }
  if (kind === 'params') delta.params = rows
  else if (kind === 'pathParams') delta.pathParams = rows
  else delta.headers = rows

  const currentTab = tab.value
  if (currentTab) tabs.patch(currentTab.id, delta)
}

/** 把界面中的 Header 行索引映射回完整的持久化 Header 数组。 */
function sourceIndexFor(kind: RowField, displayedIndex: number): number | undefined {
  const sourceIndex = kind === 'headers'
    ? visibleHeaderIndices.value[displayedIndex]
    : displayedIndex
  return sourceIndex != null && sourceIndex < rowsFor(kind).length ? sourceIndex : undefined
}

function updateRow(kind: RowField, index: number, delta: Partial<KeyValue>) {
  const sourceIndex = sourceIndexFor(kind, index)
  if (sourceIndex == null) return
  const rows = rowsFor(kind)
  const currentRow = rows[sourceIndex]
  if (!currentRow) return
  const nextRow = { ...currentRow, ...delta }
  if (kind === 'headers') editedHeaders.add(nextRow)
  patchRows(kind, rows.map((row, rowIndex) => rowIndex === sourceIndex ? nextRow : row))
}

function removeRow(kind: RowField, index: number) {
  const sourceIndex = sourceIndexFor(kind, index)
  if (sourceIndex == null) return
  patchRows(kind, rowsFor(kind).filter((_, rowIndex) => rowIndex !== sourceIndex))
}

function setAllRowsEnabled(kind: RowField, enabled: boolean) {
  if (kind !== 'headers') {
    patchRows(kind, rowsFor(kind).map((row) => ({ ...row, enabled })))
    return
  }

  const visible = new Set(visibleHeaderIndices.value)
  patchRows('headers', rowsFor('headers').map((row, index) => {
    if (!visible.has(index)) return row
    const nextRow = { ...row, enabled }
    if (editedHeaders.has(row)) editedHeaders.add(nextRow)
    return nextRow
  }))
}

function updateParameterField(
  kind: RowField,
  index: number,
  field: 'key' | 'value' | 'description',
  value: string,
) {
  if (kind === 'pathParams' && field === 'key') return
  updateRow(kind, index, { [field]: value })
}

function appendParameterRows(kind: RowField, rows: KeyValue[]) {
  if (kind === 'pathParams' || !rows.length) return
  if (kind === 'headers') rows.forEach(row => editedHeaders.add(row))
  patchRows(kind, [...rowsFor(kind), ...rows])
}

function reorderRows(kind: RowField, from: number, to: number) {
  if (kind !== 'headers') {
    const rows = [...rowsFor(kind)]
    const [moved] = rows.splice(from, 1)
    if (!moved) return
    rows.splice(to, 0, moved)
    patchRows(kind, rows)
    return
  }

  const sourceIndices = visibleHeaderIndices.value
  if (from === to || to < 0 || to >= sourceIndices.length) return
  const displayedRows = sourceIndices.map((index) => rowsFor('headers')[index]).filter((row): row is KeyValue => row != null)
  const [moved] = displayedRows.splice(from, 1)
  if (!moved) return
  displayedRows.splice(to, 0, moved)

  const nextRows = [...rowsFor('headers')]
  sourceIndices.forEach((sourceIndex, displayedIndex) => {
    const row = displayedRows[displayedIndex]
    if (row) nextRows[sourceIndex] = row
  })
  patchRows('headers', nextRows)
}

function displayedRowsFor(kind: RowField): KeyValue[] {
  return kind === 'headers' ? visibleHeaders.value : rowsFor(kind)
}

/** 用批量编辑结果替换可见 Header，保留默认隐藏的通用 Header。 */
function patchVisibleHeaders(nextVisibleRows: KeyValue[]) {
  nextVisibleRows.forEach(row => editedHeaders.add(row))
  const visible = new Set(visibleHeaderIndices.value)
  let nextVisibleIndex = 0
  const nextRows = rowsFor('headers').flatMap((row, index) => {
    if (!visible.has(index)) return [row]
    const replacement = nextVisibleRows[nextVisibleIndex]
    nextVisibleIndex += 1
    return replacement ? [replacement] : []
  })
  patchRows('headers', [...nextRows, ...nextVisibleRows.slice(nextVisibleIndex)])
}

/**
 * 批量编辑：Params 只编辑 Query 参数（Path 参数由 URL 自动识别，不参与批量），
 * Headers 仅编辑当前可见项；默认隐藏的通用 Header 会原样保留。
 */
const bulkEditing = ref(false)
const bulkDraft = ref('')
const bulkErrors = ref<ParameterParseError[]>([])
watch(bulkDraft, () => { bulkErrors.value = [] })

watch(() => tab.value?.recoveryId, () => {
  cookiesOpen.value = false
  editedHeaders = new WeakSet<KeyValue>()
  // A bulk draft belongs to the visible editor instance; changing requests
  // must not carry it into another request's document view.
  bulkEditing.value = false
  bulkDraft.value = ''
  bulkErrors.value = []
}, { immediate: true })

const bulkKind = computed<RowField | null>(() => {
  if (current.value === 'Params') return 'params'
  if (current.value === 'Headers') return 'headers'
  return null
})

function openBulkEdit() {
  const kind = bulkKind.value
  if (!kind || !tab.value) return
  bulkDraft.value = serializeParameterRows(displayedRowsFor(kind))
  bulkEditing.value = true
}

function applyBulkEdit(): boolean {
  const kind = bulkKind.value
  if (!kind) return false
  const parsed = parseParameterRows(bulkDraft.value, displayedRowsFor(kind), kind === 'headers' ? 'headers' : 'query')
  bulkErrors.value = parsed.errors
  if (parsed.errors.length) return false
  if (kind === 'headers') patchVisibleHeaders(parsed.rows)
  else patchRows(kind, parsed.rows)
  bulkEditing.value = false
  return true
}

function cancelBulkEdit() {
  bulkEditing.value = false
  bulkErrors.value = []
}

function setPanelMode(next: PanelMode) {
  const activeTab = tab.value
  if (!activeTab || next === documentationMode.value) return
  // Keep an in-progress bulk draft local. Entering a read-only view must not
  // turn a mode change into an implicit edit, dirty mark, or disk write.
  tabs.patch(activeTab.id, { requestViewMode: next })
}

function selectTab(next: PanelTab) {
  if (next === current.value) return
  if (bulkEditing.value && !applyBulkEdit()) return
  current.value = next
}

function setBodyType(nextType: BodyType) {
  if (!tab.value) return
  try { tabs.switchBodyType(tab.value.id, nextType) }
  catch (error) { tabs.patch(tab.value.id, { error: normalizeError(error) }) }
}

function bodyRows(): KeyValue[] {
  return body.value.type === 'formData' || body.value.type === 'urlEncoded' ? body.value.rows : []
}

function patchBodyRows(rows: KeyValue[]) {
  if (parameterRowsEqual(bodyRows(), rows)) return
  if (body.value.type === 'formData') patchTab({ body: { type: 'formData', rows } })
  else if (body.value.type === 'urlEncoded') patchTab({ body: { type: 'urlEncoded', rows } })
}

function updateBodyRow(index: number, delta: Partial<KeyValue>) {
  const rows = bodyRows()
  if (index < 0 || index >= rows.length) return
  patchBodyRows(rows.map((row, rowIndex) => rowIndex === index ? { ...row, ...delta } : row))
}

function removeBodyRow(index: number) {
  patchBodyRows(bodyRows().filter((_, rowIndex) => rowIndex !== index))
}

function reorderBodyRows(from: number, to: number) {
  const rows = [...bodyRows()]
  const [moved] = rows.splice(from, 1)
  if (!moved) return
  rows.splice(to, 0, moved)
  patchBodyRows(rows)
}

function patchBodyField(field: string, value: string) {
  const currentBody = body.value
  if (currentBody.type === 'binary' && field === 'path') {
    patchTab({ body: { ...currentBody, path: value } })
  } else if (currentBody.type === 'graphQl') {
    patchTab({ body: { ...currentBody, [field]: value || (field === 'operationName' ? undefined : '') } })
  }
}

async function chooseBinaryFile() {
  const selected = await openFileDialog({ multiple: false })
  if (typeof selected === 'string') patchBodyField('path', selected)
}

function patchBooleanSetting(field: 'followRedirects' | 'verifyTls' | 'sendCookies', value: string | number | null) {
  patchTab({ settings: { ...tab.value?.settings, [field]: booleanSetting(value) } })
}

function patchNumberSetting(field: 'timeoutMs' | 'maxRedirects', value: number | null) {
  patchTab({ settings: { ...tab.value?.settings, [field]: numberSetting(value, field === 'maxRedirects') } })
}

function patchVersion(value: string | number | null) {
  patchTab({ settings: { ...tab.value?.settings, httpVersion: httpVersionSetting(value) } })
}
</script>

<template>
  <section class="req">
  <NaiveThemeScope>
    <div class="tabs">
      <nav v-if="documentationMode === 'edit'" class="editor-tabs" role="tablist" aria-label="请求编辑项">
        <span v-for="t in TABS" :key="t" class="tab-item">
          <button
            type="button"
            role="tab"
            :aria-selected="current === t"
            :class="{ on: current === t }"
            @click="selectTab(t)"
          >
            {{ t }}
          </button>
        </span>
      </nav>
      <div v-else class="documentation-mode-title" aria-label="接口文档状态">
        <strong>接口文档</strong>
        <span>当前配置 · 只读</span>
      </div>
      <div class="toolbar-actions">
        <template v-if="documentationMode === 'edit' && bulkKind">
          <template v-if="bulkEditing">
            <AppButton quaternary size="small" title="放弃本次批量编辑，返回表格" @click="cancelBulkEdit">取消</AppButton>
            <AppButton quaternary size="small" class="link" title="应用批量编辑，返回表格" @click="applyBulkEdit">完成</AppButton>
          </template>
          <AppButton v-else quaternary size="small" class="link" title="以纯文本批量编辑 key: value 列表" @click="openBulkEdit">批量编辑</AppButton>
        </template>
        <div class="mode-switch" role="group" aria-label="请求区查看模式">
          <button
            type="button"
            class="mode-button"
            :class="{ on: documentationMode === 'edit' }"
            :aria-pressed="documentationMode === 'edit'"
            :disabled="!tab"
            title="调试请求参数"
            @click="setPanelMode('edit')"
          >调试</button>
          <button
            type="button"
            class="mode-button"
            :class="{ on: documentationMode === 'documentation' }"
            :aria-pressed="documentationMode === 'documentation'"
            :disabled="!tab"
            title="查看当前请求的只读接口文档"
            @click="setPanelMode('documentation')"
          >文档</button>
        </div>
      </div>
    </div>

    <div v-if="!tab" class="empty">先新建一个请求，再开始编辑。</div>
    <div v-else-if="documentationMode === 'documentation'" class="body documentation-body">
      <RequestDocumentation :documentation="requestDocumentation" :pending-bulk-edit="bulkEditing" />
    </div>
    <div v-else class="body">
      <template v-if="current === 'Params' || current === 'Headers'">
        <section v-if="bulkEditing" class="parameter-table bulk-editor">
          <textarea
            v-model="bulkDraft"
            class="bulk-textarea"
            spellcheck="false"
            aria-label="批量编辑内容"
            :placeholder="'每行 key: value 或 key=value；支持 Query String 和 Tab 分隔文本\n以 // 开头的行应用后禁用该参数'"
          />
          <p class="bulk-hint">支持 key: value 和 Tab 分隔文本；Query 参数还支持 Query String 及完整 URL 的查询部分。四列依次为名称、值、说明、类型（text/file/secret）；带引号的字段保留空格和换行。以 // 开头的行禁用该参数。</p>
          <p v-for="error in bulkErrors" :key="error.line" class="bulk-error" role="alert">第 {{ error.line }} 行：{{ error.message }}</p>
        </section>
        <template v-else>
          <section v-for="section in editorSections" :key="section.kind" class="parameter-group">
            <header class="section-head">
              <strong>{{ section.label }}</strong>
              <span>{{ section.rows.filter(row => row.enabled).length }} / {{ section.rows.length }} 项启用</span>
              <button
                v-if="section.kind === 'headers'"
                type="button"
                class="common-header-toggle"
                :aria-pressed="props.showCommonHeaders"
                :title="props.showCommonHeaders ? '隐藏客户端和协议自动生成的通用 Header' : '显示客户端和协议自动生成的通用 Header'"
                @click="toggleCommonHeaders"
              >
                {{ props.showCommonHeaders ? '隐藏通用 Header' : '显示通用 Header' }}
              </button>
            </header>
            <div v-if="section.kind === 'headers' && props.showCommonHeaders" class="common-headers" role="table" aria-label="通用请求 Headers">
              <div v-if="commonHeaders.length" class="common-header-table">
                <div class="common-header-row common-header-head" role="row"><span>名称</span><span>值</span><span>来源</span></div>
                <div v-for="header in commonHeaders" :key="header.key" class="common-header-row" role="row">
                  <code>{{ header.key }}</code><span>{{ header.value }}</span><span>自动附加</span>
                </div>
              </div>
              <p v-else class="common-header-empty">当前请求已显式配置所有可预览的通用 Header。</p>
            </div>
            <p v-if="section.kind === 'pathParams'" class="bulk-hint">参数名从 URL 模板自动同步；请修改地址以增删 Path 参数。</p>
            <div class="parameter-table">
              <ParameterEditor
                :key="`${tab.id}-${section.kind}`"
                :can-edit="parameterEditorGuard(tab.id)"
                :rows="section.rows"
                :allow-create="section.kind !== 'pathParams'"
                :read-only-key="section.kind === 'pathParams'"
                :allow-remove="section.kind !== 'pathParams'"
                :paste-format="section.kind === 'headers' ? 'headers' : 'query'"
                @append-rows="appendParameterRows(section.kind, $event)"
                @update-field="(index, field, value) => updateParameterField(section.kind, index, field, value)"
                @update-enabled="(index, enabled) => updateRow(section.kind, index, { enabled })"
                @set-all-enabled="setAllRowsEnabled(section.kind, $event)"
                @remove="removeRow(section.kind, $event)"
                @reorder="(from, to) => reorderRows(section.kind, from, to)"
              />
            </div>
          </section>
        </template>
      </template>

      <section v-else-if="current === 'Body'" class="config-block body-editor">
        <header class="config-head body-type-head">
          <AppTooltip>
            <template #trigger><strong class="hint-title">请求体类型</strong></template>
            选择发送内容的编码方式。已编辑的类型保存在本机，切回时恢复；首次进入新类型时才转换。
          </AppTooltip>
          <AppRadioGroup
            class="body-types"
            :value="bodyType"
            :options="BODY_TYPES.map((option) => ({ label: option.label, value: option.type }))"
            name="request-body-type"
            @update:value="setBodyType($event as BodyType)"
          />
        </header>

        <button v-if="tab && Object.keys(tab.bodyDrafts).length" type="button" class="text-action" @click="tabs.patch(tab.id, { bodyDrafts: {} })">清除其他 Body 类型草稿</button>
        <div class="body-content">
          <div v-if="bodyType === 'none'" class="editor-empty">此请求不发送请求体。</div>
        <JsonBodyEditor
          v-else-if="bodyType === 'json'"
          :value="bodyContent"
          @update:value="body.type === 'json' && patchTab({ body: { type: 'json', content: $event } })"
        />
        <VariableInput
          v-else-if="bodyType === 'text'"
          class="payload"
          :value="bodyContent"
          multiline
          :placeholder="bodyPlaceholder"
          spellcheck="false"
          aria-label="请求体内容"
          @update:value="body.type === 'text' && patchTab({ body: { ...body, content: $event } })"
        />
        <label v-if="bodyType === 'text'" class="content-type">
          Content-Type
          <AppInput :value="textContentType" :input-props="{ spellcheck: false }" @update:value="body.type === 'text' && patchTab({ body: { ...body, contentType: $event } })" />
        </label>
        <template v-else-if="bodyType === 'formData' || bodyType === 'urlEncoded'">
          <div class="body-parameter-table">
            <ParameterEditor
              :key="`${tab.id}-${bodyType}`"
              :can-edit="parameterEditorGuard(tab.id, bodyType)"
              :rows="bodyRows()"
              allow-create
              paste-format="form"
              @append-rows="patchBodyRows([...bodyRows(), ...$event])"
              :show-kind="bodyType === 'formData'"
              @update-field="(index, field, value) => updateBodyRow(index, { [field]: value })"
              @update-enabled="(index, enabled) => updateBodyRow(index, { enabled })"
              @update-kind="(index, kind) => updateBodyRow(index, { kind })"
              @set-all-enabled="(enabled) => patchBodyRows(bodyRows().map((row) => ({ ...row, enabled })))"
              @remove="removeBodyRow"
              @reorder="(from, to) => reorderBodyRows(from, to)"
            />
          </div>
        </template>
        <label v-else-if="bodyType === 'binary'" class="field-stack">
          <span>本地文件路径</span>
          <div class="binary-path">
            <AppInput :value="body.type === 'binary' ? body.path : ''" :input-props="{ spellcheck: false }" placeholder="C:\path\to\payload.bin" @update:value="patchBodyField('path', $event)" />
            <AppButton secondary size="small" @click="chooseBinaryFile">
              <template #icon><AppIcon :component="IconFolderOpen" :size="15" /></template>
              选择文件
            </AppButton>
          </div>
        </label>
        <div v-else-if="body.type === 'graphQl'" class="graphql-grid">
          <label class="field-stack"><span>Query</span><VariableInput :value="body.query" multiline spellcheck="false" @update:value="patchBodyField('query', $event)" /></label>
          <label class="field-stack"><span>Variables (JSON)</span><VariableInput :value="body.variables" multiline spellcheck="false" @update:value="patchBodyField('variables', $event)" /></label>
          <label class="field-stack"><span>Operation Name（可选）</span><AppInput :value="body.operationName ?? ''" @update:value="patchBodyField('operationName', $event)" /></label>
        </div>
        </div>
      </section>

      <section v-else-if="current === 'Auth'" class="config-block auth-editor">
        <AuthEditor allow-auto-refresh :key="tab.id" :value="auth" :can-edit="parameterEditorGuard(tab.id)" :fetch-token="authTokenFetcher(tab)" @update:value="patchTab({ auth: $event })" @token-updated="onTokenUpdated" />
      </section>

      <section v-else-if="current === 'Settings'" class="config-block request-settings">
        <header class="section-head"><strong>请求设置</strong><span>未设置的项目继承上级默认值</span></header>
        <div class="settings-grid">
          <label class="field-stack">
            <span>Cookie 会话（收发）</span>
            <AppSelect :value="settingBooleanValue(tab.settings.sendCookies)" :options="[{ label: '继承（默认开启）', value: 'inherit' }, { label: '开启', value: 'true' }, { label: '关闭', value: 'false' }]" @update:value="patchBooleanSetting('sendCookies', $event)" />
          </label>
          <div class="field-stack"><span>工作区 Cookie</span><AppButton @click="cookiesOpen = true">管理 Cookie 会话</AppButton></div>
          <label class="field-stack">
            <span>超时（毫秒）</span>
            <AppInputNumber :value="tab.settings.timeoutMs ?? null" :min="0" :step="1000" placeholder="继承" @update:value="patchNumberSetting('timeoutMs', $event)" />
          </label>
          <label class="field-stack">
            <span>最大重定向次数</span>
            <AppInputNumber :value="tab.settings.maxRedirects ?? null" :min="0" :max="20" :step="1" placeholder="继承" @update:value="patchNumberSetting('maxRedirects', $event)" />
          </label>
          <label class="field-stack">
            <span>跟随重定向</span>
            <AppSelect :value="settingBooleanValue(tab.settings.followRedirects)" :options="[{ label: '继承', value: 'inherit' }, { label: '开启', value: 'true' }, { label: '关闭', value: 'false' }]" @update:value="patchBooleanSetting('followRedirects', $event)" />
          </label>
          <label class="field-stack">
            <span>TLS 证书校验</span>
            <AppSelect :value="settingBooleanValue(tab.settings.verifyTls)" :options="[{ label: '继承', value: 'inherit' }, { label: '校验', value: 'true' }, { label: '忽略（不安全）', value: 'false' }]" @update:value="patchBooleanSetting('verifyTls', $event)" />
          </label>
          <label class="field-stack">
            <span>HTTP 版本</span>
            <AppSelect :value="tab.settings.httpVersion ?? 'inherit'" :options="[{ label: '继承', value: 'inherit' }, { label: 'HTTP/1.1', value: 'http1' }, { label: 'HTTP/2', value: 'http2' }]" @update:value="patchVersion($event)" />
          </label>
        </div>
      </section>

      <p v-else class="todo">
        {{ current }} —— 当前切片暂未接入。
      </p>
    </div>
  </NaiveThemeScope>
  <NaiveThemeScope v-if="cookiesOpen"><CookieManager @close="cookiesOpen = false" /></NaiveThemeScope>
  </section>
</template>

<style scoped>
.text-action { color: var(--a-primary); background: transparent; border: 1px solid var(--a-border); padding: 4px 8px; border-radius: var(--a-radius-sm); cursor: pointer; }
.bulk-error { color: var(--a-error); margin: 6px 0; font-size: var(--a-fs-xs); }
.req { display: flex; flex: 1 1 auto; flex-direction: column; min-height: 0; overflow: hidden; }
.tabs {
  min-height: var(--a-h-toolbar); flex: 0 0 auto;
  display: flex; flex-wrap: wrap; align-items: center; gap: 4px; padding: 4px 8px;
  border-bottom: 1px solid var(--a-border);
}
.editor-tabs { display: flex; flex: 1 0 auto; flex-wrap: wrap; align-items: center; gap: 4px; max-width: 100%; min-width: 0; overflow-x: auto; }
.toolbar-actions { display: flex; flex: 0 0 auto; align-items: center; gap: 4px; margin-left: auto; }
.documentation-mode-title { display: inline-flex; align-items: baseline; gap: 8px; min-width: 0; white-space: nowrap; }
.documentation-mode-title strong { color: var(--a-text); font-size: var(--a-fs-sm); font-weight: 600; }
.documentation-mode-title span { color: var(--a-text-faint); font-size: var(--a-fs-xs); }
.mode-switch { display: inline-flex; flex: 0 0 auto; gap: 1px; padding: 2px; border: 1px solid var(--a-border); border-radius: var(--a-radius-sm); background: var(--a-bg-3); }
.mode-switch .mode-button {
  height: calc(var(--a-h-control-xs) - 4px); padding: 0 8px; border: 0; border-radius: 3px;
  background: transparent; color: var(--a-text-faint); font: var(--a-fs-xs)/var(--a-lh-xs) var(--a-font-ui); cursor: pointer;
}
.mode-switch .mode-button:hover:not(:disabled) { color: var(--a-text); background: var(--a-hover); }
.mode-switch .mode-button.on { color: var(--a-primary); background: var(--a-selected); }
.mode-switch .mode-button:disabled { cursor: not-allowed; opacity: .45; }
.tabs button {
  background: transparent; border: none; color: var(--a-text-dim);
  font: var(--a-fs-sm)/var(--a-lh-sm) var(--a-font-ui); height: var(--a-h-control-xs); padding: 0 8px; border-radius: 4px; cursor: pointer;
}
.tabs button:hover { background: var(--a-hover); color: var(--a-text); }
.tabs button.on { color: var(--a-primary); background: var(--a-selected); box-shadow: none; border-radius: 6px; }
.tab-item { display: inline-flex; flex: 0 0 auto; align-items: center; height: 100%; }
.badge {
  font-size: var(--a-fs-xs); color: var(--a-text-faint);
  background: var(--a-bg-3); border-radius: var(--a-radius-pill); padding: 0 5px; margin-left: 2px;
}
.spacer { flex: 1 1 auto; }
.link { color: var(--a-primary) !important; }
.bulk-editor { display: flex; flex-direction: column; gap: 8px; min-height: 100%; }
.bulk-textarea {
  flex: 1 1 auto; min-height: 240px; width: 100%; box-sizing: border-box;
  background: var(--a-bg-3); border: 1px solid var(--a-border); border-radius: var(--a-radius-md);
  color: var(--a-text); caret-color: var(--a-text); padding: 10px; font: var(--a-fs-editor-sm)/1.6 var(--a-font-editor);
  /* 原生 textarea + 全局自定义滚动条的组合在 WebView2 下偶发光标消失，
     显式声明 text 光标强制 WebView 重绘指针。 */
  cursor: text;
}
.bulk-textarea:focus { outline: 2px solid var(--a-focus); outline-offset: -2px; border-color: var(--a-focus); }
.bulk-hint { margin: 0 2px; color: var(--a-text-faint); font-size: var(--a-fs-xs); }
.body { flex: 1 1 auto; overflow: auto; min-height: 0; padding: 8px; }
.documentation-body { padding: 0; }
.empty, .editor-empty { padding: 16px; color: var(--a-text-dim); font-size: var(--a-fs-sm); }
.config-block {
  overflow: hidden;
  border: 1px solid var(--a-border);
  border-radius: var(--a-radius-md);
  background: var(--a-bg-2);
}
.config-block + .config-block { margin-top: 8px; }
.parameter-group { overflow: hidden; border: 1px solid var(--a-border); border-radius: var(--a-radius-md); background: var(--a-bg-2); }
.parameter-group + .parameter-group { margin-top: 8px; }
.parameter-group > .section-head span { margin-left: auto; color: var(--a-text-faint); font-size: var(--a-fs-xs); font-weight: 400; }
.common-header-toggle {
  flex: 0 0 auto; height: var(--a-h-control-xs); padding: 0 7px; border: 1px solid var(--a-border);
  border-radius: var(--a-radius-sm); background: transparent; color: var(--a-text-dim);
  font: var(--a-fs-xs)/var(--a-lh-xs) var(--a-font-ui); cursor: pointer;
}
.common-header-toggle:hover { border-color: var(--a-primary); color: var(--a-primary); }
.common-header-toggle[aria-pressed='true'] { border-color: var(--a-primary); background: var(--a-selected); color: var(--a-primary); }
.common-headers { border-bottom: 1px solid var(--a-border); background: color-mix(in srgb, var(--a-bg-1) 48%, transparent); }
.common-header-table { overflow-x: auto; }
.common-header-row {
  min-height: var(--a-h-input-sm); display: grid; grid-template-columns: minmax(120px, 28%) minmax(180px, 1fr) 84px;
  border-bottom: 1px solid var(--a-border); color: var(--a-text-soft); font: var(--a-fs-xs)/var(--a-lh-xs) var(--a-font-ui);
}
.common-header-row:last-child { border-bottom: 0; }
.common-header-row > * { min-width: 0; padding: 5px 9px; overflow-wrap: anywhere; border-right: 1px solid var(--a-border); }
.common-header-row > :last-child { border-right: 0; color: var(--a-text-faint); }
.common-header-row code { color: var(--a-post); font: var(--a-fs-editor-xs)/var(--a-lh-xs) var(--a-font-editor); }
.common-header-head { background: var(--a-bg-3); color: var(--a-text-faint); font-weight: var(--a-fw-medium); }
.common-header-head span { color: inherit; }
.common-header-empty { margin: 0; padding: 9px 10px; color: var(--a-text-faint); font-size: var(--a-fs-xs); }
.parameter-table { min-width: 0; overflow-x: auto; padding: 8px; }
.config-head, .section-head {
  display: flex; align-items: center; gap: 8px;
  min-height: max(34px, var(--a-h-control-sm)); padding: 0 10px;
  border-bottom: 1px solid var(--a-border);
  background: var(--a-bg-2);
  font-size: var(--a-fs-sm);
  line-height: var(--a-lh-sm);
}
.section-head strong { font-weight: 600; }
.body-type-head { justify-content: space-between; flex-wrap: wrap; padding-top: 6px; padding-bottom: 6px; }
.hint-title { cursor: help; border-bottom: 1px dotted var(--a-text-faint); }
.app-data-table :deep(.n-data-table-th) { font-size: var(--a-fs-xs); color: var(--a-text-faint); }
.app-data-table :deep(.n-data-table-td) { height: calc(var(--a-h-input-md) + 2px); padding: 0 6px; line-height: var(--a-lh-sm); }
.app-data-table :deep(.n-data-table-th),
.app-data-table :deep(.n-data-table-td) {
  border-right: 0 !important;
  border-bottom: 0 !important;
}
.app-data-table :deep(.n-input),
.app-data-table :deep(.n-input__input-el) { height: var(--a-h-input-sm); min-height: var(--a-h-input-sm); }
.description-input { flex: 1 1 0; width: 0; min-width: 0; }
.description-input .app-input { width: 100%; }
.row-delete { flex: 0 0 28px; align-self: center; color: var(--a-text-faint); }
.row-delete.n-button--error-type { color: var(--a-error); }
.kv { width: 100%; border-collapse: collapse; font-size: var(--a-fs-sm); }
.kv th {
  text-align: left; font-weight: 500; color: var(--a-text-faint);
  padding: 4px 6px; border-bottom: 1px solid var(--a-border); position: sticky; top: 0;
  background: var(--a-bg-1);
}
.kv td { border-bottom: 1px solid var(--a-border); padding: 0; height: var(--a-row); }
.kv tr.off { opacity: 0.45; }
.c { width: 28px; text-align: center; }
.cell {
  width: 100%; height: var(--a-row); background: transparent; border: none;
  color: var(--a-text); font: var(--a-fs-editor-sm)/var(--a-lh-editor) var(--a-font-editor); padding: 0 6px;
}
.cell:focus { background: var(--a-bg-3); outline: 2px solid var(--a-focus); outline-offset: -2px; }
.del { width: var(--a-h-control-xs); height: var(--a-h-control-xs); display: inline-flex; align-items: center; justify-content: center; background: transparent; border: none; color: var(--a-text-faint); cursor: pointer; }
.del:hover { color: var(--a-error); }
.body-editor { display: flex; flex-direction: column; min-height: 100%; }
.body-content { display: flex; flex: 1 1 auto; flex-direction: column; gap: 8px; min-height: 0; padding: 8px; }
.body-parameter-table { min-width: 0; overflow-x: auto; }
.body-types { display: flex; align-items: center; flex-wrap: wrap; gap: 8px 14px; flex: 0 1 auto; min-width: 0; }
.body-type { display: inline-flex; align-items: center; gap: 4px; color: var(--a-text-dim); font-size: var(--a-fs-sm); cursor: pointer; }
.body-type:has(input:checked) { color: var(--a-text); }
.payload {
  flex: 1 1 auto; min-height: 180px; width: 100%; resize: none;
  box-sizing: border-box; background: var(--a-bg-3); border: 1px solid var(--a-border);
  border-radius: var(--a-radius-md); color: var(--a-text); padding: 10px;
  font: var(--a-fs-editor-sm)/1.5 var(--a-font-editor);
}
.payload :deep(.n-input-wrapper) { padding: 0; }
.payload :deep(.n-input__textarea-el) { min-height: 180px; padding: 10px; font: var(--a-fs-editor-sm)/1.5 var(--a-font-editor); }
.payload:focus, .content-type input:focus { border-color: var(--a-focus); outline: 2px solid var(--a-focus); outline-offset: -2px; }
.content-type { display: flex; align-items: center; gap: 8px; color: var(--a-text-dim); font-size: var(--a-fs-sm); }
.content-type input {
  flex: 1; height: var(--a-h-input-sm); box-sizing: border-box; background: var(--a-bg-3);
  border: 1px solid var(--a-border); border-radius: var(--a-radius-md); color: var(--a-text);
  padding: 0 7px; font: var(--a-fs-editor-sm)/var(--a-lh-sm) var(--a-font-editor);
}
.binary-path { display: flex; align-items: center; gap: 8px; }
.binary-path :deep(.n-input) { flex: 1 1 auto; min-width: 0; }
.body-table { border: 1px solid var(--a-border); }
.select-cell { appearance: auto; }
.field-stack { display: flex; flex-direction: column; gap: 5px; color: var(--a-text-dim); font-size: var(--a-fs-sm); }
.field-stack > input, .field-stack > select, .auth-editor select {
  min-height: var(--a-h-input-sm); box-sizing: border-box; background: var(--a-bg-3); border: 1px solid var(--a-border);
  border-radius: var(--a-radius-md); color: var(--a-text); padding: 4px 8px; font: var(--a-fs-editor-sm)/var(--a-lh-sm) var(--a-font-editor);
}
.graphql-grid { display: grid; grid-template-columns: 2fr 1fr; gap: 8px; min-height: 220px; }
.graphql-grid :deep(.n-input) { min-height: 180px; background: var(--a-bg-3); }
.graphql-grid :deep(.n-input__textarea-el) { min-height: 180px; padding: 8px; font: var(--a-fs-editor-sm)/1.5 var(--a-font-editor); }
.graphql-grid label:last-child { grid-column: 1 / -1; }
.auth-editor { display: block; padding: 12px; }
.request-settings { overflow: hidden; }
.request-settings .section-head span { margin-left: auto; color: var(--a-text-faint); font-size: var(--a-fs-xs); font-weight: 400; }
.settings-grid { display: grid; grid-template-columns: repeat(2, minmax(180px, 1fr)); gap: 14px; padding: 12px; align-content: start; }
.settings-grid :deep(.n-input-number), .settings-grid :deep(.n-select) { width: 100%; }
.todo { padding: 12px; color: var(--a-text-dim); font-size: var(--a-fs-sm); }
@media (max-width: 720px) {
  .graphql-grid, .settings-grid { grid-template-columns: 1fr; }
  .graphql-grid label:last-child { grid-column: 1; }
  .request-settings .section-head span { display: none; }
}
</style>
