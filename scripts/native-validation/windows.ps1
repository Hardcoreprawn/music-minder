param([Parameter(Mandatory)][int]$AppPid, [Parameter(Mandatory)][string]$Report)
$ErrorActionPreference = 'Stop'
$checks = @{}
function Record($name, $status, $reason) {
    $checks[$name] = @{ status = $status; reason = $reason }
}
try {
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing, System.Windows.Forms
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public class NativeWindow {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
'@
    [NativeWindow]::SetProcessDPIAware() > $null
    if (-not [Environment]::UserInteractive -or [System.Windows.Forms.SystemInformation]::VirtualScreen.Width -le 0) {
        throw 'No interactive Windows desktop available'
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(35)
    $handle = [IntPtr]::Zero
    do {
        $app = Get-Process -Id $AppPid -ErrorAction Stop
        $app.Refresh()
        $handle = $app.MainWindowHandle
        if ($handle -ne [IntPtr]::Zero) { break }
        Start-Sleep -Milliseconds 500
    } while ([DateTime]::UtcNow -lt $deadline)
    if ($handle -eq [IntPtr]::Zero) {
        Record window failed 'No app-owned main window within 35 seconds'
    } else {
        Record window passed "App PID $AppPid owns main window $handle"
        $foreground = [NativeWindow]::SetForegroundWindow($handle)
        Start-Sleep -Seconds 3
        $focusedWindow = [NativeWindow]::GetForegroundWindow() -eq $handle
        $rect = New-Object NativeWindow+RECT
        if ($foreground -and $focusedWindow -and [NativeWindow]::GetWindowRect($handle, [ref]$rect)) {
            $width = $rect.Right - $rect.Left
            $height = $rect.Bottom - $rect.Top
            if ($width -gt 0 -and $height -gt 0) {
                $bitmap = New-Object System.Drawing.Bitmap($width, $height)
                $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
                try {
                    $graphics.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bitmap.Size)
                    $bitmap.Save((Join-Path $Report 'window.png'), [System.Drawing.Imaging.ImageFormat]::Png)
                    Record screenshot passed 'Foreground app window captured using its Win32 bounds'
                } finally { $graphics.Dispose(); $bitmap.Dispose() }
            } else { Record screenshot failed 'App window has empty bounds' }
        } else { Record screenshot unsupported 'Cannot foreground app for reliable window capture' }
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($handle)
        $nodes = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants,
                              [System.Windows.Automation.Condition]::TrueCondition)
        $tree = @()
        $contentIds = @()
        foreach ($node in $nodes) {
            if ($tree.Count -ge 300) { break }
            $value = $node.Current
            $tree += @{ name = $value.Name; role = $value.ControlType.ProgrammaticName;
                        id = $value.AutomationId; focusable = $value.IsKeyboardFocusable }
            if ($value.IsContentElement -and $value.IsKeyboardFocusable -and $value.IsEnabled -and -not $value.IsOffscreen) {
                $contentIds += ($node.GetRuntimeId() -join '-')
            }
        }
        ConvertTo-Json -InputObject $tree -Depth 5 | Set-Content -Encoding UTF8 (Join-Path $Report 'accessibility-tree.json')
        if ($contentIds.Count -eq 0) {
            Record accessibility unsupported 'UIA exposes no enabled visible keyboard-focusable app controls (Iced support may be absent)'
            Record keyboard-focus unsupported 'Cannot assert keyboard focus without UIA controls'
        } else {
            Record accessibility passed "UIA exposes $($contentIds.Count) focusable content controls; this is not screen-reader certification"
            if (-not $focusedWindow) {
                Record keyboard-focus unsupported 'Cannot foreground app for keyboard input'
            } else {
                $observed = @()
                for ($i = 0; $i -lt 4; $i++) {
                    if ([NativeWindow]::GetForegroundWindow() -ne $handle) { throw 'App lost foreground before Tab input' }
                    [System.Windows.Forms.SendKeys]::SendWait('{TAB}')
                    Start-Sleep -Milliseconds 300
                    $focused = [System.Windows.Automation.AutomationElement]::FocusedElement
                    if ($null -ne $focused -and $focused.Current.ProcessId -eq $AppPid) {
                        $id = $focused.GetRuntimeId() -join '-'
                        if ($contentIds -contains $id) { $observed += $id }
                    }
                }
                ConvertTo-Json -InputObject $observed | Set-Content -Encoding UTF8 (Join-Path $Report 'focus.json')
                if (@($observed | Select-Object -Unique).Count -gt 1) {
                    Record keyboard-focus passed 'Four Tab presses changed focus across app-owned UIA elements'
                } else { Record keyboard-focus failed 'UIA controls available but Tab did not change app-owned focus' }
            }
        }
    }
} catch {
    foreach ($name in @('window', 'screenshot', 'accessibility', 'keyboard-focus')) {
        if (-not $checks.ContainsKey($name)) { Record $name unsupported "Desktop/UIA capability error: $($_.Exception.Message)" }
    }
}
foreach ($name in @('window', 'screenshot', 'accessibility', 'keyboard-focus')) {
    if (-not $checks.ContainsKey($name)) { Record $name unsupported 'Window prerequisite incomplete' }
}
$checks | ConvertTo-Json -Depth 6 | Set-Content -Encoding UTF8 (Join-Path $Report 'native-probe.json')
