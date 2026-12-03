<script setup lang="ts">
import { nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useTabsStore } from '@/stores/tabs'
import EnvironmentControls from '@/components/layout/EnvironmentControls.vue'
import { AppIcon } from '@/components/ui'
import { IconAdd, IconClose, IconDocument, IconFlash, IconStats } from '@/components/ui/icons'

/** 标签栏，34px。`•` 表示有未保存改动（02 文档 §3.2 / §4.5）。 */
const tabs = useTabsStore()
const strip = ref<HTMLElement | null>(null)
let stripObserver: ResizeObserver | undefined

function activeButton() {
  return strip.value?.querySelector<HTMLButtonElement>('[role="tab"][aria-selected="true"]')
}

function revealActiveTab() {
  activeButton()?.closest('.tab')?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
}

onMounted(() => {
  revealActiveTab()
  stripObserver = new ResizeObserver(revealActiveTab)
  if (strip.value) stripObserver.observe(strip.value)
})
onBeforeUnmount(() => stripObserver?.disconnect())
watch([() => tabs.activeId, () => tabs.tabs.length], revealActiveTab, { flush: 'post' })

async function closeTab(id: string, event: Event) {
  const container = (event.currentTarget as HTMLElement).closest('.tab')
  const restoreFocus = container?.contains(document.activeElement)
  await tabs.close(id)
  await nextTick()
  if (restoreFocus && !container?.isConnected && document.activeElement === document.body) {
    const target = activeButton() ?? strip.value?.parentElement?.querySelector<HTMLButtonElement>('.add')
    target?.focus()
  }
}

async function onTabKeydown(event: KeyboardEvent, id: string) {
  if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return
  const index = tabs.tabs.findIndex(tab => tab.id === id)
  let target: number
  switch (event.key) {
    case 'ArrowLeft': target = (index - 1 + tabs.tabs.length) % tabs.tabs.length; break
    case 'ArrowRight': target = (index + 1) % tabs.tabs.length; break
    case 'Home': target = 0; break
    case 'End': target = tabs.tabs.length - 1; break
    case 'Delete':
      event.preventDefault()
      await closeTab(id, event)
      return
    default: return
  }
  event.preventDefault()
  tabs.activate(tabs.tabs[target]!.id)
  await nextTick()
  activeButton()?.focus()
}

const methodColor: Record<string, string> = {
  GET: 'var(--a-get)',
  POST: 'var(--a-post)',
  PUT: 'var(--a-put)',
  PATCH: 'var(--a-patch)',
  DELETE: 'var(--a-delete)',
}

function tabLabel(t: { title: string; kind: string; newPanel?: boolean }) {
  return t.title
}
</script>

<template>
  <div class="tabbar">
    <div ref="strip" class="tab-strip" role="tablist" aria-label="工作区标签">
      <div
        v-for="t in tabs.tabs"
        :key="t.id"
        class="tab"
        :class="{ active: t.id === tabs.activeId, preview: t.preview }"
        role="presentation"
        @auxclick="($event.button === 1) && closeTab(t.id, $event)"
        @mousedown.middle.prevent
      >
        <button
          type="button"
          class="tab-trigger"
          role="tab"
          :tabindex="t.id === tabs.activeId ? 0 : -1"
          :aria-selected="t.id === tabs.activeId"
          :title="t.kind === 'request' && !t.newPanel ? `${t.method} ${t.url || t.title}（${tabs.stateOf(t.id)}）` : t.title"
          @click="tabs.activate(t.id)"
          @keydown="onTabKeydown($event, t.id)"
        >
          <span v-if="t.newPanel && t.kind === 'request'" class="m new-bolt" aria-hidden="true">
            <AppIcon :component="IconFlash" :size="13" />
          </span>
          <span
            v-else-if="t.kind === 'request'"
            class="m"
            :style="{ color: methodColor[t.method] ?? 'var(--a-head)' }"
          >{{ t.method }}</span>
          <span v-else class="page-icon" aria-hidden="true">
            <AppIcon :component="t.kind === 'workspace-stats' ? IconStats : IconDocument" :size="13" />
          </span>
          <span class="t">{{ tabLabel(t) }}</span>
          <span v-if="t.dirty" class="dot" aria-label="未保存">•</span>
        </button>
        <button type="button" class="x" :tabindex="t.id === tabs.activeId ? 0 : -1" :aria-label="`关闭标签：${t.title}`" :title="`关闭 ${t.title}`" @click="closeTab(t.id, $event)"><AppIcon :component="IconClose" :size="13" /></button>
      </div>
    </div>
    <button
      class="add"
      type="button"
      aria-label="新建请求"
      aria-controls="new-request-panel"
      :aria-expanded="tabs.active?.newPanel === true"
      title="新建请求"
      @click="tabs.openNewPanel()"
    >
      <AppIcon :component="IconAdd" :size="16" />
    </button>
    <EnvironmentControls />
  </div>
</template>

<style scoped>
.tabbar {
  height: var(--a-h-tabbar);
  flex: 0 0 auto;
  display: flex;
  align-items: stretch;
  background: var(--a-bg-2);
  border-bottom: 1px solid var(--a-border);
  overflow: visible;
}
.tab-strip {
  flex: 1 1 auto;
  min-width: 0;
  display: flex;
  align-items: stretch;
  overflow-x: auto;
  overflow-y: hidden;
  scrollbar-width: none;
}
.tab-strip::-webkit-scrollbar { height: 0; }
.tab {
  display: flex; align-items: center; gap: 6px;
  flex: 0 0 auto;
  min-width: 120px;
  max-width: 220px;
  padding-right: 4px;
  background: transparent;
  border: none;
  border-right: 0;
  color: var(--a-text-dim);
  font: inherit;
  cursor: pointer;
  white-space: nowrap;
}
.tab-trigger {
  display: flex; align-items: center; gap: 8px;
  flex: 1 1 auto; min-width: 0; height: 100%; padding: 0 8px 0 12px;
  border: 0; background: transparent; color: inherit; font: inherit; cursor: pointer;
}
.tab-trigger:focus-visible { outline-offset: -2px; }
.tab:hover { background: var(--a-hover); }
/* 激活态原来用 bg-1（画布色），是为了和下方内容区连成一片。改成块状分隔后
   下方是另一个块、中间隔着 gutter，这种「连接」不再存在，用 bg-1 反而会
   在块内部开一个洞。改用 bg-3（抬升面）表示选中。 */
.tab.active { background: var(--a-bg-3); color: var(--a-text); box-shadow: inset 0 -2px 0 var(--a-primary); }
.tab.preview .t { font-style: italic; }
.m { flex: 0 0 auto; font: var(--a-fw-semibold) var(--a-fs-xs) / 1 var(--a-font-mono); }
/* 新建请求面板的占位图标：与内容区「快捷请求」卡片的闪电同色（--a-primary），
   让标签图标和内容区的图标一眼对应；普通标签仍用方法彩色文本。 */
.new-bolt { display: inline-flex; align-items: center; justify-content: center; width: 14px; color: var(--a-primary); }
.page-icon { width: 14px; color: var(--a-text-faint); line-height: 1; }
.t { overflow: hidden; text-overflow: ellipsis; }
.dot { flex: 0 0 auto; color: var(--a-primary); }
.x { flex: 0 0 auto; width: 24px; height: 24px; padding: 0; border: 0; background: transparent; color: inherit; cursor: pointer; display: inline-flex; align-items: center; justify-content: center; border-radius: var(--a-radius-sm); opacity: 0.5; }
.x:hover, .x:focus-visible { background: var(--a-hover); opacity: 1; }
.add {
  flex: 0 0 auto;
  display: inline-flex; align-items: center; justify-content: center;
  width: 38px; background: transparent; border: none; color: var(--a-text-dim);
  font-size: 16px; cursor: pointer;
}
.add:hover { background: var(--a-hover); color: var(--a-text); }
</style>
