<#
.SYNOPSIS
    Gives a Windows CI runner a speaker and a microphone.

.DESCRIPTION
    Installs two virtual audio devices and turns on microphone access.

      Speakers (Scream)     what calling applications play on: the borrower's side
      VB-CABLE               whatever is played into CABLE Input is heard on the
                            microphone "CABLE Output": the agent's side

    Two devices, because one cable would play the borrower into the agent's microphone
    and no test could tell the channels apart.

    FOR THROWAWAY MACHINES ONLY. It installs third-party kernel drivers and trusts their
    publishers. Nothing here belongs on anybody's own PC, and nothing here is shipped.
#>
[CmdletBinding()]
param([string] $WorkDir = (Join-Path ([IO.Path]::GetTempPath()) "sentinel-audio"))

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
if (-not $env:CI) { throw "Refusing to install test drivers outside CI. Set CI=1 if this machine is disposable." }

# Pinned by commit and by hash. To move to another version, change both.
$scream = "https://raw.githubusercontent.com/duncanthrax/scream/d789743c248b11d1df7e5ecc546b1bc60b90cd91/Install"
$files = @(
    @{ Name = "devcon.exe";        Url = "$scream/helpers/devcon-x64.exe";      Sha256 = "97cff42f8c0fe4fbdf991273159516bf78090625a933c3983ebd6f62284e329a" }
    @{ Name = "scream\Scream.inf"; Url = "$scream/driver/x64/Scream.inf";       Sha256 = "541c9ad90617c1bad01d0cade37778ce4ba657679328f0c5696ac35c6c9deea6"; Crlf = $true }
    @{ Name = "scream\Scream.sys"; Url = "$scream/driver/x64/Scream.sys";       Sha256 = "2a904d9b09162beac9e975330f29712e009a710828e8cb6c63a6c2eff9152ce1" }
    @{ Name = "scream\scream.cat"; Url = "$scream/driver/x64/scream.cat";       Sha256 = "7154ae3ac1a65b1bcf400f1eedb3074c4c018b44a66e3230fc3943b02ceb0737" }
    # VB-CABLE is donationware that may not be redistributed, so it always comes from
    # its vendor and is never put in a cache or an artifact.
    @{ Name = "vbcable.zip";       Url = "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip"; Sha256 = "bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90" }
)

function Get-Pinned($file) {
    $path = Join-Path $WorkDir $file.Name
    New-Item -ItemType Directory -Force (Split-Path $path) | Out-Null
    for ($try = 1; ; $try++) {
        try { Invoke-WebRequest $file.Url -OutFile $path -TimeoutSec 60; break }
        catch { if ($try -ge 4) { throw }; Start-Sleep (5 * $try) }
    }
    # Git stores this file with other line endings than the ones its catalogue vouches for.
    if ($file.ContainsKey("Crlf")) {
        [IO.File]::WriteAllText($path, ([IO.File]::ReadAllText($path) -replace "`r?`n", "`r`n"), [Text.Encoding]::Latin1)
    }
    $got = (Get-FileHash $path -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Host "$($file.Name)  $got"
    if ($got -ne $file.Sha256) { throw "$($file.Name): expected SHA-256 $($file.Sha256)" }
    $path
}

function Add-ToStore($certificate, $name) {
    $store = [Security.Cryptography.X509Certificates.X509Store]::new($name, "LocalMachine")
    $store.Open("ReadWrite"); $store.Add($certificate); $store.Close()
}

# Windows asks a person before installing a driver from a publisher it has not seen.
function Add-TrustedPublisher($signedFile) {
    $sig = Get-AuthenticodeSignature $signedFile
    if ($sig.SignerCertificate) { Add-ToStore $sig.SignerCertificate "TrustedPublisher" }
}

# An expired signature on a catalogue makes Windows ask whatever its publisher. The
# catalogue only vouches for the files it lists, whose hashes are pinned above, so sign it
# again here with a certificate made for the occasion. The driver itself keeps its own
# signature, which is the one the kernel checks.
function Update-CatalogSignature($catalog) {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=Sentinel CI" `
        -CertStoreLocation Cert:\LocalMachine\My
    Add-ToStore $cert "Root"
    Add-ToStore $cert "TrustedPublisher"
    $sig = Set-AuthenticodeSignature $catalog $cert -HashAlgorithm SHA256
    if ($sig.Status -ne "Valid") { throw "signing ${catalog}: $($sig.StatusMessage)" }
}

# Why an installation is stuck: what it is asking, and what the installer logged.
function Write-InstallProblem {
    & "$PSScriptRoot\screenshot.ps1" "out\driver-install.png"
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $any = [Windows.Automation.Condition]::TrueCondition
    foreach ($w in [Windows.Automation.AutomationElement]::RootElement.FindAll("Children", $any)) {
        Write-Host "window: $($w.Current.Name) [$($w.Current.ClassName)]"
        if ($w.Current.ClassName -match "^#32770|Dialog|Xaml") {
            foreach ($e in $w.FindAll("Descendants", $any)) { Write-Host "    $($e.Current.Name)" }
        }
    }
    Get-Content "$env:windir\INF\setupapi.dev.log" -Tail 60 | Out-Host
}

function Install-AudioDriver($inf, $hardwareId) {
    # With a time limit, because a question nobody can answer would otherwise wait for ever.
    $p = Start-Process $devcon "install", "`"$inf`"", $hardwareId -PassThru -NoNewWindow
    if (-not $p.WaitForExit(60000)) {
        Write-InstallProblem
        $p.Kill()
        throw "installing $inf did not finish"
    }
    $dev = @(Get-PnpDevice -Class MEDIA | Where-Object { $_.HardwareID -contains $hardwareId })
    $dev | Format-Table Status, Problem, FriendlyName, InstanceId -AutoSize | Out-String | Write-Host
    $ok = $dev.Count -gt 0 -and -not ($dev | Where-Object Status -ne "OK")
    if (-not $ok) { & $devcon remove $hardwareId | Out-Host }
    $ok
}

Write-Host "secure boot: $(try { Confirm-SecureBootUEFI } catch { 'not available' })"
New-Item -ItemType Directory -Force $WorkDir | Out-Null
$paths = @{}
foreach ($f in $files) { $paths[$f.Name] = Get-Pinned $f }
$devcon = $paths["devcon.exe"]
$cable = Join-Path $WorkDir "vbcable"
Expand-Archive $paths["vbcable.zip"] $cable -Force

# The audio services are set to manual on Windows Server.
Set-Service AudioEndpointBuilder -StartupType Automatic
Set-Service Audiosrv -StartupType Automatic
Start-Service AudioEndpointBuilder, Audiosrv

# Microphone access, for the machine, for this user, and for desktop programs. Without
# it a capture stream opens and delivers silence, or fails with E_ACCESSDENIED.
foreach ($hive in "HKLM:", "HKCU:") {
    foreach ($sub in "microphone", "microphone\NonPackaged") {
        $key = "$hive\SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\$sub"
        New-Item $key -Force | Out-Null
        Set-ItemProperty $key Value Allow
    }
}

# Scream is a network sound card. Keep what it sends on this machine.
$opt = "HKLM:\SYSTEM\CurrentControlSet\Services\Scream\Options"
New-Item $opt -Force | Out-Null
Set-ItemProperty $opt UnicastIPv4 "127.0.0.1" -Type String
Set-ItemProperty $opt UnicastPort 4010 -Type DWord

Get-ChildItem $cable -Filter *.cat | ForEach-Object { Add-TrustedPublisher $_.FullName }
$ok = $false
# The Windows 10 driver first; Windows Server may refuse its attestation signature.
foreach ($inf in "vbMmeCable64_win10.inf", "vbMmeCable64_win7.inf") {
    if (Install-AudioDriver (Join-Path $cable $inf) "VBAudioVACWDM") { $ok = $true; break }
}
if (-not $ok) { throw "VB-CABLE did not start" }

Update-CatalogSignature $paths["scream\scream.cat"]
if (-not (Install-AudioDriver $paths["scream\Scream.inf"] "*Scream")) { throw "Scream did not start" }

Restart-Service AudioEndpointBuilder -Force
Start-Service Audiosrv
