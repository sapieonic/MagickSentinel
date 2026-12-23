<#
.SYNOPSIS
    Shows each state of the widget in turn and saves a picture of it.

.PARAMETER Demo
    The widget_demo example.
#>
param(
    [Parameter(Mandatory)] [string] $Demo,
    [Parameter(Mandatory)] [string] $Out,
    # Print the pictures into the log too, for a reader who cannot download artifacts.
    [switch] $Print
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
New-Item -ItemType Directory -Force $Out | Out-Null
$states = "signed-out", "not-set-up", "signing-in", "ready", "recording", "recording-b", "offline", "blocked", "microphone-off", "last-call-lost"
$blank = $null
foreach ($state in $states) {
    $p = Start-Process $Demo "6", $state -PassThru -RedirectStandardError "$Out\$state.err.txt"
    Start-Sleep 3
    if ($p.HasExited) { throw "${state}: the widget exited with $($p.ExitCode): $(Get-Content -Raw "$Out\$state.err.txt")" }
    $p.Refresh()
    "{0,-12} working set {1:n1} MB, private {2:n1} MB, {3} ms of CPU in 3 s" -f $state,
        ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB), $p.TotalProcessorTime.TotalMilliseconds
    $png = Join-Path $Out "$state.png"
    & "$PSScriptRoot\screenshot.ps1" $png

    # It sits in the bottom right corner, above the taskbar.
    $work = [Windows.Forms.Screen]::PrimaryScreen.WorkingArea
    $size = [Drawing.Size]::new([Math]::Min(420, $work.Width), [Math]::Min(260, $work.Height))
    $corner = [Drawing.Rectangle]::new([Drawing.Point]::new($work.Right - $size.Width, $work.Bottom - $size.Height), $size)
    $full = [Drawing.Bitmap]::new($png)
    $crop = $full.Clone($corner, $full.PixelFormat)
    $stream = [IO.MemoryStream]::new()
    $crop.Save($stream, [Drawing.Imaging.ImageFormat]::Png)
    $full.Dispose()
    [IO.File]::WriteAllBytes("$Out\$state.widget.png", $stream.ToArray())
    if ($Print) {
        Write-Host "::group::$state.png"
        Write-Host "PNG:${state}:$([Convert]::ToBase64String($stream.ToArray()))"
        Write-Host "::endgroup::"
    }
    if (-not $p.WaitForExit(10000)) { $p.Kill(); throw "${state}: the widget did not close" }
    if ($p.ExitCode) { throw "${state}: exit code $($p.ExitCode)" }
    if (-not $blank) {
        Start-Sleep 1
        & "$PSScriptRoot\screenshot.ps1" "$Out\no-widget.png"
        $blank = (Get-FileHash "$Out\no-widget.png").Hash
    }
    if ((Get-FileHash $png).Hash -eq $blank) { throw "${state}: nothing was drawn" }
}
