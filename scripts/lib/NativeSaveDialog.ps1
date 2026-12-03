param(
  [Parameter(Mandatory=$true)][int]$AppPid,
  [Parameter(Mandatory=$true)][ValidateSet('save', 'cancel')][string]$Action,
  [Parameter(Mandatory=$true)][string]$DataRoot,
  [string]$Destination
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class NativeSaveControls {
  public delegate bool EnumProc(IntPtr hwnd, IntPtr data);
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr hwnd, EnumProc callback, IntPtr data);
  [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr hwnd);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hwnd, StringBuilder text, int count);
  [DllImport("user32.dll")] public static extern IntPtr GetDlgItem(IntPtr hwnd, int id);
  [DllImport("user32.dll")] public static extern bool IsWindowEnabled(IntPtr hwnd);
  [DllImport("user32.dll", CharSet=CharSet.Unicode, EntryPoint="SendMessageW")]
  public static extern IntPtr SetText(IntPtr hwnd, uint message, IntPtr wparam, string value);
  [DllImport("user32.dll", EntryPoint="SendMessageW")]
  public static extern IntPtr SendMessage(IntPtr hwnd, uint message, IntPtr wparam, IntPtr lparam);
  public static string ClassOf(IntPtr hwnd) { var text = new StringBuilder(256); GetClassName(hwnd, text, text.Capacity); return text.ToString(); }
  public static IntPtr[] Children(IntPtr hwnd) { var children = new List<IntPtr>(); EnumChildWindows(hwnd, (child, data) => { children.Add(child); return true; }, IntPtr.Zero); return children.ToArray(); }
}
"@

if ($Action -eq 'save') {
  $safeRoot = [IO.Path]::GetFullPath($DataRoot).TrimEnd('\') + '\'
  $target = [IO.Path]::GetFullPath($Destination)
  if (-not $target.StartsWith($safeRoot, [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Save destination must stay inside the isolated E2E data root.'
  }
}

$dialogCondition = [System.Windows.Automation.AndCondition]::new(
  [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, $AppPid),
  [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ClassNameProperty, '#32770'))
$deadline = [DateTime]::UtcNow.AddSeconds(20)
$dialog = $null
while ($null -eq $dialog -and [DateTime]::UtcNow -lt $deadline) {
  $dialog = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst([System.Windows.Automation.TreeScope]::Children, $dialogCondition)
  if ($null -eq $dialog) { Start-Sleep -Milliseconds 100 }
}
if ($null -eq $dialog) { throw "Native save dialog was not found for PID $AppPid." }
$handle = [IntPtr]$dialog.Current.NativeWindowHandle

if ($Action -eq 'save') {
  # Explorer's native file-name edit is not consistently exposed as a writable
  # UIA ValuePattern. Address the actual Win32 edit inside this process's dialog.
  $edit = [IntPtr]::Zero
  $editDeadline = [DateTime]::UtcNow.AddSeconds(10)
  while ($edit -eq [IntPtr]::Zero -and [DateTime]::UtcNow -lt $editDeadline) {
    $children = [NativeSaveControls]::Children($handle)
    foreach ($candidate in $children) {
      if ([NativeSaveControls]::ClassOf($candidate) -eq 'Edit' -and
          [NativeSaveControls]::GetDlgCtrlID($candidate) -in @(1001, 1152, 1148)) {
        $edit = $candidate
        break
      }
    }
    if ($edit -eq [IntPtr]::Zero) { Start-Sleep -Milliseconds 100 }
  }
  if ($edit -eq [IntPtr]::Zero) {
    $details = @($children | Where-Object { [NativeSaveControls]::ClassOf($_) -match 'Edit|ComboBox' } | ForEach-Object {
      @{ id = [NativeSaveControls]::GetDlgCtrlID($_); class = [NativeSaveControls]::ClassOf($_) }
    }) | ConvertTo-Json -Compress
    throw "Native file-name edit was not found. Edit control IDs: $details"
  }
  $null = [NativeSaveControls]::SetText($edit, 0x000C, [IntPtr]::Zero, $target)
}

$buttonId = if ($Action -eq 'save') { 1 } else { 2 }
$button = [NativeSaveControls]::GetDlgItem($handle, $buttonId)
if ($button -eq [IntPtr]::Zero) { throw "Native dialog action $buttonId was not found." }
$null = [NativeSaveControls]::SendMessage($button, 0x00F5, [IntPtr]::Zero, [IntPtr]::Zero)
Write-Output "Native dialog $Action completed."
