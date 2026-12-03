import type { RequestSettings } from '@/ipc'

export type InheritedBoolean = 'inherit' | 'true' | 'false'

export function settingBooleanValue(value: boolean | null | undefined): InheritedBoolean {
  return value == null ? 'inherit' : value ? 'true' : 'false'
}

export function booleanSetting(value: string | number | null): boolean | undefined {
  if (value === 'true') return true
  if (value === 'false') return false
  return undefined
}

export function numberSetting(value: number | null, allowZero = false): number | undefined {
  if (value === null || !Number.isFinite(value) || value < 0) return undefined
  const rounded = Math.round(value)
  return rounded === 0 && !allowZero ? undefined : rounded
}

export function httpVersionSetting(value: string | number | null): RequestSettings['httpVersion'] {
  if (value === 'http1' || value === 'http2') return value
  return undefined
}
