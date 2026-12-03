import { spawn, spawnSync } from 'node:child_process'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'

if (process.platform !== 'win32') {
  console.error('Desktop E2E requires Windows and WebView2.')
  process.exit(1)
}

// Prefer PowerShell 7; a stock Windows installation only has PowerShell 5.1.
const probe = spawnSync('where.exe', ['pwsh.exe'], { encoding: 'utf8', windowsHide: true })
const shell = probe.status === 0
  ? probe.stdout.trim().split(/\r?\n/)[0]
  : join(process.env.SystemRoot ?? 'C:\\Windows', 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe')
const child = spawn(shell, ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File',
  fileURLToPath(new URL('./test-e2e-windows.ps1', import.meta.url))], {
  stdio: 'inherit', windowsHide: true,
})
child.on('error', error => {
  console.error(`Cannot start desktop E2E: ${error.message}`)
  process.exitCode = 1
})
child.on('exit', code => { process.exitCode = code ?? 1 })
