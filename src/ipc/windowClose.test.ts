import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const native = vi.hoisted(() => ({ close: vi.fn(), destroy: vi.fn(), listen: vi.fn() }))
vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: () => ({ close: native.close, destroy: native.destroy, onCloseRequested: native.listen }),
}))

type CloseHandler = (event: { preventDefault: () => void }) => void | Promise<void>
let handler: CloseHandler

beforeEach(() => {
  vi.resetModules()
  vi.resetAllMocks()
  vi.stubGlobal('window', { __TAURI_INTERNALS__: { invoke: vi.fn() } })
  native.listen.mockImplementation((fn: CloseHandler) => { handler = fn; return () => {} })
  native.destroy.mockResolvedValue(undefined)
})
afterEach(() => vi.unstubAllGlobals())

describe('native window close guard', () => {
  it('waits for saving and destroys the window without requesting another close event', async () => {
    const { windowControls } = await import('./index')
    let finish!: (value: boolean) => void
    const prepare = vi.fn(() => new Promise<boolean>(resolve => { finish = resolve }))
    const failed = vi.fn()
    await windowControls.installCloseGuard(prepare, failed)

    const preventDefault = vi.fn()
    const closing = handler({ preventDefault })
    await handler({ preventDefault })
    expect(preventDefault).toHaveBeenCalledTimes(2)
    expect(prepare).toHaveBeenCalledOnce()
    expect(native.destroy).not.toHaveBeenCalled()

    finish(true)
    await closing
    expect(native.destroy).toHaveBeenCalledOnce()
    expect(native.close).not.toHaveBeenCalled()
    expect(failed).not.toHaveBeenCalled()
  })

  it('keeps the window open after cancellation and allows another attempt', async () => {
    const { windowControls } = await import('./index')
    const prepare = vi.fn().mockResolvedValueOnce(false).mockResolvedValueOnce(true)
    await windowControls.installCloseGuard(prepare, vi.fn())

    await handler({ preventDefault: vi.fn() })
    expect(native.destroy).not.toHaveBeenCalled()
    await handler({ preventDefault: vi.fn() })
    expect(prepare).toHaveBeenCalledTimes(2)
    expect(native.destroy).toHaveBeenCalledOnce()
  })

  it.each(['prepare', 'destroy'] as const)('reports a %s failure and permits retry', async stage => {
    const { windowControls } = await import('./index')
    const error = new Error(`${stage} failed`)
    const prepare = vi.fn().mockResolvedValue(true)
    if (stage === 'prepare') prepare.mockRejectedValueOnce(error)
    else native.destroy.mockRejectedValueOnce(error)
    const failed = vi.fn()
    await windowControls.installCloseGuard(prepare, failed)

    await handler({ preventDefault: vi.fn() })
    expect(failed).toHaveBeenCalledExactlyOnceWith(error)
    if (stage === 'prepare') expect(native.destroy).not.toHaveBeenCalled()

    await handler({ preventDefault: vi.fn() })
    expect(prepare).toHaveBeenCalledTimes(2)
    expect(native.destroy).toHaveBeenCalledTimes(stage === 'prepare' ? 1 : 2)
    expect(native.close).not.toHaveBeenCalled()
  })

  it('serializes repeated close events while native destruction is pending', async () => {
    const { windowControls } = await import('./index')
    let finish!: () => void
    native.destroy.mockImplementationOnce(() => new Promise<void>(resolve => { finish = resolve }))
    const prepare = vi.fn().mockResolvedValue(true)
    await windowControls.installCloseGuard(prepare, vi.fn())

    const closing = handler({ preventDefault: vi.fn() })
    await Promise.resolve()
    await handler({ preventDefault: vi.fn() })
    expect(prepare).toHaveBeenCalledOnce()
    expect(native.destroy).toHaveBeenCalledOnce()
    finish()
    await closing
  })
})
