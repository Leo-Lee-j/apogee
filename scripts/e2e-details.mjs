import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { spawn } from 'node:child_process'

// Include every byte value, including NUL and invalid UTF-8.
export const binaryFixture = Buffer.from(Array.from({ length: 4096 }, (_, i) => i % 256))

function nativeDialog(appPid, root, action, destination = '') {
  const script = fileURLToPath(new URL('./lib/NativeSaveDialog.ps1', import.meta.url))
  const shell = join(process.env.SystemRoot ?? 'C:\\Windows', 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe')
  const helper = spawn(shell, ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script,
    '-AppPid', String(appPid), '-Action', action, '-DataRoot', root, '-Destination', destination], {
    windowsHide: true, timeout: 35_000, stdio: ['ignore', 'pipe', 'pipe'],
  })
  let output = ''
  helper.stdout.on('data', chunk => { output += chunk })
  helper.stderr.on('data', chunk => { output += chunk })
  return new Promise((resolve, reject) => {
    helper.once('error', reject)
    helper.once('exit', code => code === 0 ? resolve() : reject(new Error(`Native dialog ${action} failed (${code}): ${output}`)))
  })
}

export async function checkWorkspaceDetails(page, root, base, appPid) {
  // Exercise the real HTTP pipeline, native dialog and Rust binary-copy path.
  await page.keyboard.press('Control+t')
  await page.getByRole('textbox', { name: '请求地址', exact: true }).fill(base + '/details/binary')
  await page.getByRole('button', { name: '发送请求', exact: true }).click()
  const response = page.locator('.resp')
  await response.locator('.file-response-card').waitFor()
  assert.equal(await response.locator('.file-response-card h3').innerText(), '测试响应.bin')
  const save = response.getByRole('button', { name: '另存响应体', exact: true })
  const destination = join(root, '响应 导出.bin')
  await Promise.all([nativeDialog(appPid, root, 'save', destination), save.click()])
  await response.getByRole('status').filter({ hasText: '已保存' }).waitFor()
  assert.deepEqual(readFileSync(destination), binaryFixture, 'native response save must preserve all bytes')
  await Promise.all([nativeDialog(appPid, root, 'cancel'), save.click()])
  await page.waitForFunction(() => !document.querySelector('.resp [aria-label="另存响应体"]')?.disabled)
  assert.equal(await response.locator('.copy-state').count(), 0, 'cancel must not report a successful save')
  assert.deepEqual(readFileSync(destination), binaryFixture, 'cancel must leave the previous file intact')
  console.log('E2E details: real binary request, Unicode save path, byte-for-byte native save and dialog cancellation passed')

  // Header copy feedback must survive a second copy and expire in its own context.
  await response.getByRole('tab', { name: /^Headers/ }).click()
  const copy = response.getByRole('button', { name: '复制当前响应内容', exact: true })
  await copy.click()
  await response.getByRole('status').filter({ hasText: '已复制' }).waitFor()
  await page.waitForTimeout(1100)
  await copy.click()
  await page.waitForTimeout(900)
  assert.equal(await response.locator('.copy-state').innerText(), '已复制')
  await response.getByRole('tab', { name: /^Cookies/ }).click()
  assert.equal(await response.locator('.copy-state').count(), 0, 'feedback must reset when the viewed section changes')

  await page.evaluate(async () => {
    const { useTabsStore } = await import('/src/stores/tabs.ts')
    const tabs = useTabsStore()
    for (let i = 0; i < 12; i++) tabs.open({ title: `Details request ${i + 1} with a long title` })
  })
  const strip = page.getByRole('tablist', { name: '工作区标签', exact: true })
  const active = strip.locator('[role="tab"][aria-selected="true"]')
  await page.waitForFunction(() => {
    const strip = document.querySelector('.tab-strip')
    const active = strip?.querySelector('.tab.active')
    if (!active) return false
    const a = active.getBoundingClientRect(), b = strip.getBoundingClientRect()
    return a.left >= b.left - 1 && a.right <= b.right + 1
  })
  assert(await page.getByRole('button', { name: '新建请求', exact: true }).isVisible())
  assert.equal(await strip.locator('button button').count(), 0)
  await active.focus()
  await page.keyboard.press('Home')
  await page.keyboard.press('End')
  assert.match(await active.innerText(), /Details request 12/)
  await page.keyboard.press('Delete')
  await page.waitForFunction(() => document.querySelector('.tab.active [role="tab"]') === document.activeElement)
  assert.match(await active.innerText(), /Details request 11/)
  await strip.locator('.tab.active .x').focus()
  await page.keyboard.press('Enter')
  await page.waitForFunction(() => document.querySelector('.tab.active [role="tab"]') === document.activeElement)
  assert.match(await active.innerText(), /Details request 10/)
  console.log('E2E details PASS: native response copy feedback, tab overflow, fixed add button, keyboard navigation and close-focus recovery')
}
