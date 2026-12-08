import type { Body, KeyValue, RequestSpec } from '@/ipc'
import { replacePathParameters } from './requestParameters'

export type CurlShell = 'posix' | 'powershell'
export interface CurlExportResult { command: string; warnings: string[] }

function fail(message: string, hint: string): never {
  throw { kind: 'parse', message, hints: [{ label: hint }] }
}

function quote(value: string, shell: CurlShell): string {
  if (value.includes('\u0000')) fail('命令不能包含 NUL 字符', '移除参数中的 NUL 字符后重试')
  // PowerShell also treats typographic single quotes as string delimiters.
  return shell === 'powershell' ? `'${value.replace(/['\u2018-\u201b]/g, char => char + char)}'` : `'${value.replaceAll("'", `'"'"'`)}'`
}

/** Export editable templates only. Never resolve secrets or perform OAuth exchanges. */
export function buildCurlExport(spec: RequestSpec, shell: CurlShell = 'posix'): CurlExportResult {
  const args = ['--globoff', '--request', spec.method || 'GET']
  const warnings = ['导出当前编辑模板；环境 Host、变量值、集合/文件夹设置和 Cookie 会话需在终端补全。命令包含当前填写的参数和凭据。']
  const headers = (spec.headers ?? []).filter(h => h.enabled && h.key.trim())
  const hasHeader = (name: string) => headers.some(h => h.key.trim().toLowerCase() === name)
  const header = (key: string, value: string) => {
    if (/[\r\n]/.test(key + value) || key.includes(':')) fail('Header 格式无法导出', '移除 Header 名称中的冒号及名称或值中的换行')
    // cURL uses a trailing semicolon for an explicitly empty header.
    args.push('--header', value ? `${key}: ${value}` : `${key};`)
  }
  const auth = spec.auth
  if (!hasHeader('authorization')) {
    if (auth?.type === 'oauth1' || auth?.type === 'jwt') {
      fail('此鉴权需要发送时签名，无法直接生成 cURL', '使用 Postman 集合导出保留 OAuth 1.0 / JWT 配置，或提供已签名的 Authorization Header')
    }
    if (auth?.type === 'basic') args.push('--user', `${auth.username}:${auth.password}`)
    else if (auth?.type === 'bearer') header('Authorization', `Bearer ${auth.token}`)
    else if (auth?.type === 'oauth2') {
      header('Authorization', `${auth.headerPrefix ? `${auth.headerPrefix} ` : ''}${auth.accessToken}`)
      warnings.push('OAuth 2.0 仅导出当前 Access Token；终端命令不会自动获取或刷新 Token。')
    }
  }
  if (!auth || auth.type === 'inherit') warnings.push('当前请求使用继承鉴权；请在命令中补上所属集合或文件夹的鉴权。')
  if (auth?.type === 'apiKey') {
    if (!auth.key.trim()) fail('API Key 参数名不能为空', '在 Auth 面板填写参数名后重试')
    if (auth.location === 'header' && !hasHeader(auth.key.trim().toLowerCase())) header(auth.key.trim(), auth.value)
    if (auth.location === 'cookie' && !hasHeader('cookie')) {
      if (/[;=\r\n]/.test(auth.key) || /[;\r\n]/.test(auth.value)) fail('API Key Cookie 格式无效', '移除 Cookie 名称中的等号及名称或值中的分号、换行')
      header('Cookie', `${auth.key}=${auth.value}`)
    }
  }
  for (const item of headers) header(item.key.trim(), item.value)
  appendBody(args, spec.body ?? { type: 'none' }, hasHeader('content-type'), header)
  if (spec.method.toUpperCase() === 'HEAD') {
    if (spec.body && spec.body.type !== 'none') fail('cURL 的 HEAD 模式不能同时携带请求体', '将 Body 切换为 none，或在应用中发送此请求')
    args.push('--head')
  }
  const settings = spec.settings
  if (settings?.verifyTls === false) args.push('--insecure')
  if (settings?.followRedirects) {
    args.push('--location')
    if (settings.maxRedirects != null) args.push('--max-redirs', String(settings.maxRedirects))
  }
  if (settings?.timeoutMs) args.push('--max-time', String(settings.timeoutMs / 1000))
  if (settings?.httpVersion === 'http1') args.push('--http1.1')
  if (settings?.httpVersion === 'http2') args.push('--http2')
  if (settings?.retryCount) warnings.push('请求重试策略未导出；请按终端使用场景设置重试参数。')
  args.push('--url', buildExportUrl(spec))
  let stdin = ''
  const dataIndex = args.indexOf('--data-raw')
  if (shell === 'posix' && dataIndex >= 0 && /[^\x00-\x7f]/.test(args[dataIndex + 1])) {
    // Git's native curl may recode Unicode argv through the Windows code page.
    // Bash's printf builtin streams UTF-8 bytes without a native argv round-trip.
    stdin = `printf '%s' ${quote(args[dataIndex + 1], shell)} |\n`
    args.splice(dataIndex, 2, '--data-binary', '@-')
  }
  const continuation = shell === 'powershell' ? ' `\n    ' : ' \\\n  '
  const parts = [shell === 'powershell' ? 'curl.exe' : 'curl']
  const flags = new Set(['--globoff', '--head', '--insecure', '--location', '--http1.1', '--http2'])
  for (let index = 0; index < args.length; index++) {
    const option = args[index]
    parts.push(flags.has(option) ? option : option + ' ' + quote(args[++index], shell))
  }
  const command = stdin + parts.join(continuation)
  // PowerShell 7.3+ Standard mode preserves embedded double quotes for native argv.
  return { command: shell === 'powershell' ? `& {\n  $PSNativeCommandArgumentPassing = 'Standard'\n  ${command}\n}` : command, warnings }
}

export function exportCurl(spec: RequestSpec, shell: CurlShell = 'posix'): string {
  return buildCurlExport(spec, shell).command
}

function appendBody(args: string[], body: Body, explicitType: boolean, header: (key: string, value: string) => void) {
  const contentType = (value: string) => { if (!explicitType) header('Content-Type', value) }
  switch (body.type) {
    case 'none': return
    case 'json': contentType('application/json'); args.push('--data-raw', body.content); return
    case 'text':
      // An empty value disables cURL's default form Content-Type.
      if (!explicitType && !body.contentType.trim()) args.push('--header', 'Content-Type:')
      else contentType(body.contentType)
      args.push('--data-raw', body.content); return
    case 'binary':
      checkFile(body.path)
      if (!explicitType) args.push('--header', 'Content-Type:')
      args.push('--data-binary', `@${body.path}`); return
    case 'urlEncoded':
      contentType('application/x-www-form-urlencoded')
      args.push('--data-raw', body.rows.filter(row => row.enabled && row.key).map(row => `${encodeTemplate(row.key)}=${encodeTemplate(row.value)}`).join('&'))
      return
    case 'formData':
      if (explicitType) fail('form-data 不能手动设置 Content-Type', '禁用 Header 面板中的 Content-Type，让 cURL 自动生成 boundary')
      if (!body.rows.some(row => row.enabled && row.key.trim())) fail('form-data 没有可导出的字段', '添加并启用表单字段，或将 Body 切换为 none')
      for (const row of body.rows.filter(row => row.enabled && row.key.trim())) {
        if (/[=\r\n]/.test(row.key)) fail('表单字段名无法用 cURL 表达', '移除 form-data 字段名中的等号和换行后重试')
        if (row.kind === 'file') {
          checkFile(row.value)
          const path = row.value.replaceAll('\\', '\\\\').replaceAll('"', '\\"')
          args.push('--form', `${row.key}=@"${path}"`)
        } else args.push('--form-string', `${row.key}=${row.value}`)
      }
      return
    case 'graphQl': {
      let variables: unknown
      try { variables = JSON.parse(body.variables.trim() || '{}') }
      catch { fail('GraphQL Variables 不是合法 JSON', '检查 Body 面板中的 Variables JSON 语法后重试') }
      const payload: Record<string, unknown> = { query: body.query, variables }
      if (body.operationName?.trim()) payload.operationName = body.operationName
      contentType('application/json')
      args.push('--data-raw', JSON.stringify(payload)); return
    }
  }
}

function checkFile(path: string) {
  if (!path.trim() || path === '-') fail('尚未选择可导出的上传文件', '选择本地文件；cURL 的 - 路径代表标准输入，不能用于此导出')
}

/** Keep {{variables}} editable while encoding literal values like the Rust sender. */
function encodeTemplate(value: string, path = false): string {
  return value.split(/(\{\{[^{}]+\}\})/g).map(part => {
    if (/^\{\{[^{}]+\}\}$/.test(part)) return part
    let encoded: string
    try { encoded = encodeURIComponent(part).replace(/[!'()*]/g, char => `%${char.charCodeAt(0).toString(16).toUpperCase()}`) }
    catch { fail('参数包含无效的 Unicode 字符', '重新输入 Path 或 Query 参数中的无效字符后重试') }
    return path ? encoded.replaceAll('%2F', '/') : encoded
  }).join('')
}

function buildExportUrl(spec: RequestSpec): string {
  let url = spec.url.trim()
  if (!url) fail('URL 为空', '在地址栏填写接口地址后重试')
  if (!url.split(/[?#]/, 1)[0].includes('://') && !url.startsWith('{{')) url = `https://${url}`
  // Reuse the editor's path token rules, preserving the first enabled duplicate.
  const values = new Map<string, KeyValue>()
  for (const row of spec.pathParams ?? []) if (row.enabled && row.key && !values.has(row.key)) values.set(row.key, row)
  url = replacePathParameters(url, (name, token) => values.has(name) ? encodeTemplate(values.get(name)!.value, true) : token)
  const hash = url.indexOf('#')
  const fragment = hash < 0 ? '' : url.slice(hash)
  if (hash >= 0) url = url.slice(0, hash)
  const query = (spec.params ?? []).filter(row => row.enabled && row.key).map(row => `${encodeTemplate(row.key)}=${encodeTemplate(row.value)}`)
  const auth = spec.auth
  if (auth?.type === 'apiKey' && auth.location === 'query') query.push(`${encodeTemplate(auth.key)}=${encodeTemplate(auth.value)}`)
  if (query.length) url += `${url.includes('?') ? /[?&]$/.test(url) ? '' : '&' : '?'}${query.join('&')}`
  return url + fragment
}
