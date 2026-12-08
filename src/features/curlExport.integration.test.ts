import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { execFile } from 'node:child_process'
import { createServer, type Server } from 'node:http'
import { existsSync } from 'node:fs'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { promisify } from 'node:util'
import { exportCurl, type CurlShell } from './curlExport'
import type { KeyValue, RequestSpec } from '@/ipc'

const execute = promisify(execFile)
const row = (key: string, value: string, kind: KeyValue['kind'] = 'text'): KeyValue => ({ key, value, enabled: true, kind })
const bash = process.platform === 'win32'
  ? [join(process.env.LOCALAPPDATA ?? '', 'Programs/Git/bin/bash.exe'), 'C:/Program Files/Git/bin/bash.exe'].find(existsSync) ?? ''
  : '/bin/bash'
const targets: { shell: CurlShell; binary: string; enabled: boolean }[] = [
  { shell: 'powershell', binary: 'pwsh', enabled: process.platform === 'win32' },
  { shell: 'posix', binary: bash, enabled: existsSync(bash) },
]

for (const target of targets) describe.runIf(target.enabled)('exported cURL over loopback: ' + target.shell, () => {
  let server: Server
  let origin: string
  let directory: string
  beforeEach(async () => {
    directory = await mkdtemp(join(tmpdir(), 'apogee-curl-export-'))
    server = createServer(async (request, response) => {
      const chunks: Buffer[] = []
      for await (const chunk of request) chunks.push(Buffer.from(chunk))
      response.setHeader('Content-Type', 'application/json; charset=utf-8')
      response.end(JSON.stringify({ method: request.method, url: request.url, headers: request.headers,
        rawHeaders: request.rawHeaders, body: Buffer.concat(chunks).toString('utf8') }))
    })
    await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve))
    const address = server.address()
    if (!address || typeof address === 'string') throw new Error('loopback address missing')
    origin = 'http://127.0.0.1:' + address.port
  })
  afterEach(async () => {
    await new Promise<void>((resolve, reject) => server.close(error => error ? reject(error) : resolve()))
    await rm(directory, { recursive: true, force: true })
  })
  async function send(extra: Partial<RequestSpec>) {
    const command = exportCurl({ method: 'POST', url: origin + '/echo', auth: { type: 'none' }, settings: { timeoutMs: 5_000 }, ...extra }, target.shell)
    // A UTF-8 script avoids Windows' legacy code-page conversion of bash -c argv.
    const script = join(directory, 'request.sh')
    if (target.shell === 'posix') await writeFile(script, command, 'utf8')
    const args = target.shell === 'powershell'
      ? ['-NoProfile', '-NonInteractive', '-EncodedCommand', Buffer.from(command, 'utf16le').toString('base64')]
      : ['--noprofile', '--norc', script.replaceAll('\\', '/')]
    // Match Git Bash's interactive PATH, using its UTF-8-capable curl build.
    const path = process.platform === 'win32' && target.shell === 'posix'
      ? join(dirname(dirname(bash)), 'mingw64/bin') + ';' + process.env.PATH : process.env.PATH
    const { stdout } = await execute(target.binary, args, { timeout: 15_000, windowsHide: true,
      env: { ...process.env, PATH: path, NO_PROXY: '*', no_proxy: '*', LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8' } })
    return JSON.parse(stdout) as { method: string; url: string; body: string; headers: Record<string, string>; rawHeaders: string[] }
  }
  it('transmits JSON, quotes, shell metacharacters and manual headers unchanged', async () => {
    const content = JSON.stringify({ text: "O'Reilly $HOME $(echo changed) \"quote\"\nnext", unicode: '中文 ‘curly’ ‚base‛' })
    const result = await send({ url: origin + '/:id/:identifier?existing=1#ignored',
      pathParams: [row('id', 'org/repo a'), row('identifier', 'long')],
      params: [row('q', 'a & b'), row('q', '')], body: { type: 'json', content },
      auth: { type: 'bearer', token: 'ignored' }, headers: [row('Authorization', 'Custom literal'), row('Content-Type', 'application/custom'), row('X-Empty', '')] })
    expect(result.url).toBe('/org/repo%20a/long?existing=1&q=a%20%26%20b&q=')
    expect(result.body).toBe(content)
    expect(result.headers.authorization).toBe('Custom literal')
    expect(result.headers['content-type']).toBe('application/custom')
    expect(result.headers['x-empty']).toBe('')
    expect(result.rawHeaders.filter(value => value.toLowerCase() === 'content-type')).toHaveLength(1)
  }, 20_000)
  it('transmits form strings literally and uploads a path containing multipart separators', async () => {
    const path = join(directory, "part's a,b;c.txt")
    await writeFile(path, 'file payload')
    const result = await send({ body: { type: 'formData', rows: [
      row('text', '@definitely-not-a-file;type=text/plain'), row('other', '<not-a-file'), row('upload', path, 'file'),
    ] } })
    expect(result.headers['content-type']).toMatch(/^multipart\/form-data; boundary=/)
    expect(result.body).toContain('@definitely-not-a-file;type=text/plain')
    expect(result.body).toContain('<not-a-file')
    expect(result.body).toContain("filename=\"part's a,b;c.txt\"")
    expect(result.body).toContain('file payload')
  }, 20_000)
  it('preserves encoded form names, duplicate values and special characters', async () => {
    const result = await send({ body: { type: 'urlEncoded', rows: [row('a=b&c', 'x+y !'), row('a=b&c', ''), row('汉', '字')] } })
    expect(result.headers['content-type']).toBe('application/x-www-form-urlencoded')
    expect([...new URLSearchParams(result.body)]).toEqual([['a=b&c', 'x+y !'], ['a=b&c', ''], ['汉', '字']])
  }, 20_000)
  it('uploads binary file content without introducing a form Content-Type', async () => {
    const path = join(directory, 'binary.txt')
    await writeFile(path, 'binary\0payload\r\n')
    const result = await send({ body: { type: 'binary', path } })
    expect(result.body).toBe('binary\0payload\r\n')
    expect(result.headers['content-type']).toBeUndefined()
  }, 20_000)
})
