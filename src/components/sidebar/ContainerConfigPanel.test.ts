import { afterEach, describe, expect, it, vi } from 'vitest'
import * as Vue from 'vue'
import { createRenderer, h, nextTick, ssrContextKey } from 'vue'
import { createPinia, setActivePinia } from 'pinia'
import { compileScript, compileTemplate, parse } from 'vue/compiler-sfc'
import { ScriptTarget, transpileModule } from 'typescript'
import { ipc, type RequestSettings, type WorkspaceContainer, type WorkspaceNode } from '@/ipc'
import { useAppStore } from '@/stores/app'
import { useEditorRecoveryStore } from '@/stores/editorRecovery'
import { useWorkspaceStore } from '@/stores/workspace'

vi.mock('@/features/oauth2TokenOperation', () => ({ useOAuth2TokenActions: () => () => vi.fn() }))
vi.mock('@/components/ui', async () => {
  const { defineComponent, h } = await import('vue')
  const stub = (name: string) => defineComponent({ inheritAttrs: false,
    setup: (_, { attrs, slots }) => () => h(name, attrs, slots.default?.()) })
  return Object.fromEntries(['AppAlert', 'AppButton', 'AppCheckbox', 'AppIcon', 'AppInput', 'AppInputNumber', 'AppSelect'].map(name => [name, stub(name)]))
})
vi.mock('naive-ui', async () => {
  const { defineComponent, h } = await import('vue')
  const stub = defineComponent({ setup: (_, { slots }) => () => h('div', slots.default?.()) })
  return { NBreadcrumb: stub, NBreadcrumbItem: stub, NTimeline: stub, NTimelineItem: stub }
})
vi.mock('@/components/request/AuthEditor.vue', () => ({ default: { render: () => null } }))
vi.mock('@/components/layout/WorkspaceContent.vue', async () => {
  const { defineComponent, h } = await import('vue')
  return { default: defineComponent({ setup: (_, { slots }) => () => h('div', [slots.primary?.(), slots.secondary?.()]) }) }
})
vi.mock('@/components/layout/WorkspaceToolbar.vue', async () => {
  const { defineComponent, h } = await import('vue')
  return { default: defineComponent({ setup: (_, { slots }) => () => h('div', slots.default?.()) }) }
})
vi.mock('@/components/layout/WorkspaceForm.vue', async () => {
  const { defineComponent, h } = await import('vue')
  return { default: defineComponent({ setup: (_, { slots }) => () => h('div', slots.default?.()) }) }
})
vi.mock('@/components/layout/WorkspaceField.vue', async () => {
  const { defineComponent, h } = await import('vue')
  return { default: defineComponent({ setup: (_, { slots }) => () => h('div', slots.default?.()) }) }
})
import ContainerConfigPanel from './ContainerConfigPanel.vue'
import source from './ContainerConfigPanel.vue?raw'

const { descriptor } = parse(source)
const { bindings } = compileScript(descriptor, { id: 'container-config-test' })
const template = compileTemplate({ source: descriptor.template!.content, filename: 'ContainerConfigPanel.vue', id: 'container-config-test',
  compilerOptions: { mode: 'function', bindingMetadata: bindings } })
if (template.errors.length) throw new Error(String(template.errors[0]))
Object.assign(ContainerConfigPanel, { render: new Function('Vue', transpileModule(template.code,
  { compilerOptions: { target: ScriptTarget.ES2022 } }).outputText)(Vue) })

interface Node {
  type: string
  text: string
  props: Record<string, unknown>
  children: Node[]
  parent: Node | null
}
function node(type: string, text = ''): Node { return { type, text, props: {}, children: [], parent: null } }
const renderer = createRenderer<Node, Node>({
  createElement: type => node(type), createText: text => node('#text', text), createComment: text => node('#comment', text),
  setText: (node, text) => { node.text = text }, setElementText: (node, text) => { node.text = text; node.children = [] },
  parentNode: node => node.parent, nextSibling: node => node.parent?.children[node.parent.children.indexOf(node) + 1] ?? null,
  patchProp: (node, key, _, value) => { node.props[key] = value },
  insert: (node, parent, anchor) => {
    if (node.parent) node.parent.children.splice(node.parent.children.indexOf(node), 1)
    const position = anchor ? parent.children.indexOf(anchor) : -1
    parent.children.splice(position < 0 ? parent.children.length : position, 0, node); node.parent = parent
  },
  remove: node => { if (node.parent) node.parent.children.splice(node.parent.children.indexOf(node), 1); node.parent = null },
})
function find(root: Node, predicate: (node: Node) => boolean): Node[] {
  return [...(predicate(root) ? [root] : []), ...root.children.flatMap(child => find(child, predicate))]
}
function text(root: Node): string { return root.text + root.children.map(text).join('') }
function trigger(node: Node, name: string, value: unknown) {
  const handler = node.props[name]
  expect(handler).toBeTypeOf('function')
  ;(handler as (value: unknown) => void)(value)
}
const mounted: { unmount: () => void }[] = []
afterEach(() => { for (const app of mounted.splice(0)) app.unmount(); vi.restoreAllMocks() })

async function mount(settings: RequestSettings[] = [{}]) {
  const pinia = createPinia(); setActivePinia(pinia)
  const workspace = useWorkspaceStore(), app = useAppStore(), editors = useEditorRecoveryStore()
  app.settings = { ...app.settings, timeoutMs: 12_000, verifyTls: false }
  workspace.workspaceId = 'workspace'; workspace.sessionId = 'session'
  workspace.nodes = settings.map((_, i): WorkspaceNode => ({ id: String(i), parentId: i ? String(i - 1) : null,
    name: `Layer ${i}`, depth: i, kind: i ? 'folder' : 'collection', isFolder: true, expanded: true, debugCaseCount: 0 }))
  const stored = new Map(settings.map((value, i): [string, WorkspaceContainer] => [String(i),
    { id: String(i), name: `Layer ${i}`, auth: { type: 'inherit' }, settings: value, variables: [] }]))
  vi.spyOn(ipc, 'workspaceReadContainer').mockImplementation(async id => structuredClone(stored.get(id)!))
  const save = vi.spyOn(ipc, 'workspaceSaveContainer').mockImplementation(async value => {
    stored.set(value.id, structuredClone(value)); return structuredClone(value)
  })
  vi.spyOn(workspace, 'load').mockResolvedValue(undefined)
  const root = node('root')
  const instance = renderer.createApp({ render: () => h(ContainerConfigPanel, { nodeId: String(settings.length - 1) }) })
  instance.use(pinia); instance.provide(ssrContextKey, { modules: new Set() }); instance.mount(root); mounted.push(instance)
  await nextTick(); await nextTick(); await nextTick()
  return { root, app, editors, stored, save, selects: () => find(root, n => n.type === 'AppSelect'),
    numbers: () => find(root, n => n.type === 'AppInputNumber') }
}

describe('container configuration inheritance', () => {
  it('keeps root settings inherited and offers an explicit way to restore application defaults', async () => {
    const panel = await mount()
    expect(panel.selects()[0].props.value).toBe('inherit')
    expect(panel.selects()[1].props.value).toBe('inherit')
    expect(panel.selects()[0].props.options).toContainEqual({ value: 'inherit', label: '使用默认值（开启）' })
    expect(panel.selects()[1].props.options).toContainEqual({ value: 'inherit', label: '使用默认值（忽略）' })
    trigger(panel.selects()[1], 'onUpdate:value', 'true'); await nextTick()
    expect(panel.editors.containers['0'].value.settings.verifyTls).toBe(true)
    trigger(panel.selects()[1], 'onUpdate:value', 'inherit'); await nextTick()
    expect(panel.editors.containers['0'].value.settings.verifyTls).toBeUndefined()
    expect(await panel.editors.saveContainer('0')).toBe(true)
    expect(panel.save).toHaveBeenCalledWith(expect.objectContaining({ settings: { verifyTls: undefined } }), { type: 'inherit' })
  })

  it('uses live application defaults instead of hardcoded timeout and TLS values', async () => {
    const panel = await mount([{}, {}])
    expect(panel.numbers()[0].props.placeholder).toBe('使用默认值（12000 ms）')
    expect(panel.selects()[1].props.options).toContainEqual({ value: 'inherit', label: '继承上级（忽略）' })
    panel.app.settings.timeoutMs = 9000; panel.app.settings.verifyTls = true; await nextTick()
    expect(panel.numbers()[0].props.placeholder).toBe('使用默认值（9000 ms）')
    expect(panel.selects()[1].props.options).toContainEqual({ value: 'inherit', label: '继承上级（校验）' })
    expect(panel.editors.containers['1'].value.settings).toEqual({})
  })

  it('resolves each setting from the nearest explicit ancestor, preserving false and zero', async () => {
    const panel = await mount([{ timeoutMs: 4000, maxRedirects: 5, followRedirects: true, verifyTls: true },
      { maxRedirects: 0, followRedirects: false }, {}])
    expect(panel.numbers()[0].props.placeholder).toBe('继承上级（4000 ms）')
    expect(panel.numbers()[1].props.placeholder).toBe('继承上级（0 次）')
    expect(panel.selects()[0].props.options).toContainEqual({ value: 'inherit', label: '继承上级（关闭）' })
    expect(panel.selects()[1].props.options).toContainEqual({ value: 'inherit', label: '继承上级（校验）' })
    expect(panel.editors.containers['2'].value.settings).toEqual({})
  })

  it('updates the inherited value when an ancestor override is cleared, without copying it into the child', async () => {
    const panel = await mount([{ timeoutMs: 4000, verifyTls: true }, { timeoutMs: 2000, verifyTls: false }, {}])
    expect(panel.numbers()[0].props.placeholder).toBe('继承上级（2000 ms）')
    const parent = panel.editors.containers['1'].value
    panel.editors.edit({ ...parent, settings: { timeoutMs: undefined, verifyTls: undefined } }); await nextTick()
    expect(panel.numbers()[0].props.placeholder).toBe('继承上级（4000 ms）')
    expect(panel.selects()[1].props.options).toContainEqual({ value: 'inherit', label: '继承上级（校验）' })
    expect(await panel.editors.saveContainer('1')).toBe(true)
    expect(panel.stored.get('1')!.settings.verifyTls).toBeUndefined()
    expect(panel.editors.containers['2'].value.settings).toEqual({})
  })

  it('treats backend null fields as inherited in both controls and the chain summary', async () => {
    const nullable = { timeoutMs: null, maxRedirects: null, followRedirects: null, verifyTls: null } as unknown as RequestSettings
    const panel = await mount([nullable, nullable])
    expect(panel.numbers()[0].props.placeholder).toBe('使用默认值（12000 ms）')
    expect(panel.selects().every(select => select.props.value === 'inherit')).toBe(true)
    expect(text(panel.root)).not.toContain('nullms')
    expect(text(panel.root)).not.toContain('不跟随重定向')
    expect(text(panel.root)).toContain('未设置请求参数')
  })
})
