import { describe, expect, it } from 'vitest'
import type { AuthConfig, KeyValue, RequestSpec } from '@/ipc'
import { buildCurlExport, exportCurl } from './curlExport'
import { selectAuth } from './requestAuth'

const row = (key: string, value: string, extra: Partial<KeyValue> = {}): KeyValue => ({ enabled: true, key, value, ...extra })
const spec = (extra: Partial<RequestSpec> = {}): RequestSpec => ({ method: 'GET', url: 'https://example.test/items', auth: { type: 'none' }, ...extra })

describe('cURL request templates', () => {
  it('substitutes complete path tokens only and preserves slash values', () => {
    const command = exportCurl(spec({ url: 'https://example.test/:id/:identifier/{id}/{{id}}/literal:id/{{{id}}}?q=:id#/:id',
      pathParams: [row('id', 'org/repo a?'), row('id', 'ignored'), row('identifier', 'long')] }))
    expect(command).toContain('https://example.test/org/repo%20a%3F/long/org/repo%20a%3F/org/repo%20a%3F/literal:id/{{{id}}}?q=:id#/:id')
    expect(command).not.toContain('ignored')
  })
  it.each(['', '?', '?a=1&', '?a=1'])('appends duplicate query values before fragments (%s)', suffix => {
    const command = exportCurl(spec({ url: 'https://example.test/items' + suffix + '#fragment?x=1',
      params: [row('q', 'a b'), row('q', ''), row('off', 'no', { enabled: false }), row('', 'no')],
      auth: { type: 'apiKey', key: 'api key', value: 'a&b', location: 'query' } }))
    const prefix = suffix.includes('a=1') ? '?a=1&' : '?'
    expect(command).toContain('items' + prefix + 'q=a%20b&q=&api%20key=a%26b#fragment?x=1')
    expect(command).not.toContain('off=')
  })
  it('preserves variable templates in every URL component and form values', () => {
    const command = exportCurl(spec({ url: '{{host}}/users/:id', pathParams: [row('id', '{{user}}')],
      params: [row('q', '{{search}} a!')], body: { type: 'urlEncoded', rows: [row('a&=', '{{value}} &')] } }))
    expect(command).toContain('{{host}}/users/{{user}}?q={{search}}%20a%21')
    expect(command).toContain('a%26%3D={{value}}%20%26')
    expect(command).toContain('--globoff')
  })
  it('uses https for bare hostnames and keeps disabled path values untouched', () => {
    expect(exportCurl(spec({ url: 'example.test/:id', pathParams: [row('id', 'off', { enabled: false })] }))).toContain('https://example.test/:id')
  })
  it('respects manual Authorization and Content-Type headers', () => {
    const command = exportCurl(spec({ auth: { type: 'bearer', token: 'ignored-secret' },
      headers: [row('authorization', 'Custom manual'), row('content-type', 'application/custom'), row('X-Off', 'off', { enabled: false })],
      body: { type: 'json', content: '{"ok":true}' } }))
    expect(command).not.toContain('ignored-secret')
    expect(command).not.toContain('application/json')
    expect(command).not.toContain('X-Off')
    expect(command).toContain('authorization: Custom manual')
    expect(command).toContain('content-type: application/custom')
  })
  it.each(['header', 'cookie'] as const)('respects manual API Key %s overrides', location => {
    const command = exportCurl(spec({ auth: { type: 'apiKey', location, key: 'X-Key', value: 'ignored-secret' },
      headers: [row(location === 'header' ? 'x-key' : 'Cookie', 'manual')] }))
    expect(command).toContain('manual')
    expect(command).not.toContain('ignored-secret')
  })
  it.each(['oauth1', 'jwt'] as const)('rejects unsigned %s and allows an explicit signature', type => {
    const auth: AuthConfig = selectAuth(type, { type: 'none' })
    expect(() => exportCurl(spec({ auth }))).toThrowError()
    expect(exportCurl(spec({ auth, headers: [row('Authorization', 'signed')] }))).toContain('Authorization: signed')
  })
  it('exports only the active OAuth2 token, never the refresh or client secret', () => {
    const result = buildCurlExport(spec({ auth: { type: 'oauth2', accessToken: 'active', headerPrefix: '',
      tokenRequest: { tokenUrl: 'https://auth.test', clientId: 'id', clientSecret: 'private-client', refreshToken: 'private-refresh', scope: '', clientAuth: 'basic' } } }))
    expect(result.command).toContain('Authorization: active')
    expect(result.command).not.toContain('private-')
    expect(result.warnings.join('')).toContain('不会自动获取或刷新')
  })
  it('warns about inherited configuration without mutating the request', () => {
    const request = spec({ auth: { type: 'inherit' }, params: [row('q', 'a')] })
    const before = JSON.stringify(request)
    expect(buildCurlExport(request).warnings.join('')).toContain('继承鉴权')
    expect(JSON.stringify(request)).toBe(before)
  })
  it('does not interpret form text as file input or multipart attributes', () => {
    const command = exportCurl(spec({ body: { type: 'formData', rows: [row('literal', '@secret;type=text/plain'), row('other', '<file'), row('upload', 'C:\\a,b;c.txt', { kind: 'file' })] } }))
    expect(command.match(/--form-string/g)).toHaveLength(2)
    expect(command).toContain('literal=@secret;type=text/plain')
    expect(command).toContain('upload=@"C:\\\\a,b;c.txt"')
  })
  it('rejects manual multipart Content-Type and invalid GraphQL with actionable errors', () => {
    for (const request of [
      spec({ body: { type: 'formData', rows: [] }, headers: [row('Content-Type', 'multipart/form-data')] }),
      spec({ body: { type: 'graphQl', query: 'query { a }', variables: '{bad-private-value' } }),
    ]) {
      try { exportCurl(request); expect.unreachable('must reject') }
      catch (error) { expect(error).toMatchObject({ kind: 'parse', hints: [{ label: expect.any(String) }] }); expect(JSON.stringify(error)).not.toContain('bad-private-value') }
    }
  })
  it('serializes GraphQL and treats whitespace variables as an empty object', () => {
    const command = exportCurl(spec({ body: { type: 'graphQl', query: 'query Q { a }', variables: '  ', operationName: 'Q' } }))
    expect(command).toContain('{"query":"query Q { a }","variables":{},"operationName":"Q"}')
  })
  it('exports explicit empty headers and suppresses automatic type for raw text', () => {
    const command = exportCurl(spec({ headers: [row('X-Empty', '')], body: { type: 'text', content: '@literal', contentType: '' } }))
    expect(command).toContain('X-Empty;')
    expect(command).toContain("'Content-Type:'")
    expect(command).toContain('--data-raw')
  })
  it('exports HEAD and explicit network settings', () => {
    const command = exportCurl(spec({ method: 'HEAD', settings: { verifyTls: false, followRedirects: true, maxRedirects: 3, timeoutMs: 1250, httpVersion: 'http1' } }))
    for (const option of ['--head', '--insecure', '--location', '--max-redirs', '--max-time', '1.25', '--http1.1']) expect(command).toContain(option)
  })
  it('rejects empty URLs, NUL arguments and unsupported stdin paths', () => {
    for (const request of [spec({ url: ' ' }), spec({ body: { type: 'text', content: '\0', contentType: '' } }), spec({ body: { type: 'binary', path: '-' } })]) {
      expect(() => exportCurl(request)).toThrowError()
    }
  })
  it('rejects incomplete multipart, incompatible HEAD bodies and invalid Unicode', () => {
    for (const request of [
      spec({ body: { type: 'formData', rows: [row('off', 'x', { enabled: false })] } }),
      spec({ method: 'HEAD', body: { type: 'json', content: '{}' } }),
      spec({ params: [row('q', '\ud800')] }),
    ]) {
      try { exportCurl(request); expect.unreachable('must reject') }
      catch (error) { expect(error).toMatchObject({ kind: 'parse', hints: [{ label: expect.any(String) }] }) }
    }
  })
  it('uses curl.exe and scoped native argument mode in PowerShell', () => {
    const command = exportCurl(spec({ headers: [row('X-Name', "O'Reilly $HOME")] }), 'powershell')
    expect(command).toContain('curl.exe')
    expect(command).toContain("$PSNativeCommandArgumentPassing = 'Standard'")
    expect(command).toContain("'X-Name: O''Reilly $HOME'")
  })
})
