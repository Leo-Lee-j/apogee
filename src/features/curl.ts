import { ipc, type RequestSpec } from '@/ipc'

export interface CurlImportResult {
  spec: RequestSpec
  warnings: string[]
}

export async function importCurl(command: string): Promise<CurlImportResult> {
  return ipc.curlImport(command.trim())
}

export { buildCurlExport, exportCurl, type CurlShell, type CurlExportResult } from './curlExport'
