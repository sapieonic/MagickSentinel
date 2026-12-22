<#
.SYNOPSIS
    Saves a picture of the whole desktop.
#>
param([Parameter(Mandatory)] [string] $Path)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
$full = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
New-Item -ItemType Directory -Force (Split-Path $full) | Out-Null
$area = [Windows.Forms.SystemInformation]::VirtualScreen
$bitmap = [Drawing.Bitmap]::new($area.Width, $area.Height)
[Drawing.Graphics]::FromImage($bitmap).CopyFromScreen($area.Location, [Drawing.Point]::Empty, $area.Size)
$bitmap.Save($full, [Drawing.Imaging.ImageFormat]::Png)
Write-Host "saved $full ($($area.Width)x$($area.Height))"
