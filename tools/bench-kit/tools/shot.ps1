# shot.ps1 [-Out file.png] [-Width 960]: a picture of the game's window only (not the screen), scaled down.
param([string]$Out = "$PSScriptRoot\shot.png", [int]$Width = 960)
# -Remote runs (tools\remote-name.txt): the picture through the layer's remote block (shot_request); else as before.
$rn = Join-Path $PSScriptRoot 'remote-name.txt'
if (Test-Path $rn) {
    $full = [IO.Path]::GetFullPath($Out)
    $code = "import sys; sys.path.insert(0, r'$PSScriptRoot'); import rclient; r = rclient.get(); print('ok' if r and r.shot(r'$full') else 'no')"
    $res = ($code | & (& (Join-Path $PSScriptRoot '..\kit-config.ps1')).Python - 2>$null)   # (kit) Python from kit-config.json
    if ($res -eq 'ok') { Write-Output "$Out via the remote block"; exit 0 }
}
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System; using System.Runtime.InteropServices;
public class W {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
}
'@
$p = Get-Process darner -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output 'no game window'; exit 1 }
$h = $p.MainWindowHandle
$r = New-Object W+RECT
[void][W]::GetClientRect($h, [ref]$r)
$w = $r.R - $r.L; $ht = $r.B - $r.T
if ($w -le 0 -or $ht -le 0) { Write-Output "window has no area (minimized: $([W]::IsIconic($h)))"; exit 1 }
$bmp = New-Object System.Drawing.Bitmap $w, $ht
$g = [System.Drawing.Graphics]::FromImage($bmp)
$dc = $g.GetHdc()
$ok = [W]::PrintWindow($h, $dc, 3)      # client area only, rendered content
$g.ReleaseHdc($dc); $g.Dispose()
$nh = [int]($ht * $Width / $w)
$small = New-Object System.Drawing.Bitmap $bmp, $Width, $nh
$small.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
Write-Output "$Out ${w}x${ht} -> ${Width}x${nh} printed=$ok minimized=$([W]::IsIconic($h)) foreground=$([W]::GetForegroundWindow() -eq $h) title=$($p.MainWindowTitle)"
