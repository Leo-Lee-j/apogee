import assert from 'node:assert/strict'

export async function curlExport(page) {
  const fixture = await page.evaluate(async () => {
    const tabs = (await import('/src/stores/tabs.ts')).useTabsStore()
    const previousId = tabs.activeId
    const tab = tabs.open({ title: 'cURL export fixture', method: 'POST', url: 'https://example.test/users/:id#fragment',
      pathParams: [{ key: 'id', value: 'org/repo', enabled: true }],
      params: [{ key: 'q', value: 'a b', enabled: true }], body: { type: 'json', content: '{"unsaved":true}' }, dirty: true })
    window.__curlClipboard = navigator.clipboard.writeText
    navigator.clipboard.writeText = async text => { window.__curlCopied = text }
    return { id: tab.id, previousId }
  })
  try {
    await page.getByRole('button', { name: 'cURL', exact: true }).click()
    const modal = page.locator('.app-modal').filter({ has: page.locator('.curl-export') })
    const preview = page.getByRole('textbox', { name: 'cURL 命令预览', exact: true })
    await preview.waitFor()
    const powershell = await preview.inputValue()
    assert.match(powershell, /curl\.exe/)
    assert.match(powershell, /users\/org\/repo\?q=a%20b#fragment/)
    assert.ok(powershell.includes('{"unsaved":true}'))
    await modal.getByText('当前请求使用继承鉴权', { exact: false }).waitFor()
    await modal.getByRole('button', { name: '复制命令', exact: true }).click()
    await modal.getByRole('button', { name: '已复制', exact: true }).waitFor()
    assert.equal(await page.evaluate(() => window.__curlCopied), powershell)
    await modal.locator('.shell-selector .app-select').click()
    await page.getByText('Bash / Git Bash / WSL', { exact: true }).click()
    await page.waitForFunction(() => document.querySelector('.curl-export textarea')?.value.startsWith('curl'))
    const posix = await preview.inputValue()
    assert.ok(!posix.includes('curl.exe'))
    await modal.getByRole('button', { name: '复制命令', exact: true }).waitFor()
    if (process.env.APOGEE_E2E_CURL_SCREENSHOT) await page.screenshot({ path: process.env.APOGEE_E2E_CURL_SCREENSHOT })

    await page.evaluate(() => { navigator.clipboard.writeText = async () => { throw new Error('clipboard fixture') } })
    await modal.getByRole('button', { name: '复制命令', exact: true }).click()
    await modal.getByText('复制命令失败', { exact: false }).waitFor()
    await page.evaluate(async () => {
      const tabs = (await import('/src/stores/tabs.ts')).useTabsStore()
      tabs.patch(tabs.activeId, { body: { type: 'graphQl', query: 'query { a }', variables: '{bad' } })
    })
    await modal.getByText('GraphQL Variables 不是合法 JSON', { exact: false }).waitFor()
    assert.equal(await modal.getByRole('button', { name: '复制命令', exact: true }).isDisabled(), true)
    assert.equal(await preview.count(), 0, 'old command must disappear on validation failure')
    await page.evaluate(async () => {
      const tabs = (await import('/src/stores/tabs.ts')).useTabsStore()
      tabs.patch(tabs.activeId, { body: { type: 'none' } })
    })
    await preview.waitFor()
    assert.equal(await modal.getByRole('button', { name: '复制命令', exact: true }).isEnabled(), true)
    await page.evaluate(async id => (await import('/src/stores/tabs.ts')).useTabsStore().activate(id), fixture.previousId)
    await preview.waitFor({ state: 'hidden' })
    await page.evaluate(async id => {
      const tabs = (await import('/src/stores/tabs.ts')).useTabsStore()
      tabs.patch(id, { historyPreview: true }); tabs.activate(id)
    }, fixture.id)
    assert.equal(await page.getByRole('button', { name: 'cURL', exact: true }).isDisabled(), true)
    console.log('E2E cURL PASS: unsaved template, shell switch, clipboard success/failure, validation recovery, tab isolation and history guard')
  } finally {
    await page.evaluate(async ({ id, previousId }) => {
      navigator.clipboard.writeText = window.__curlClipboard
      delete window.__curlClipboard; delete window.__curlCopied
      const tabs = (await import('/src/stores/tabs.ts')).useTabsStore()
      tabs.patch(id, { dirty: false }); await tabs.close(id)
      if (previousId) tabs.activate(previousId)
    }, fixture)
  }
}
