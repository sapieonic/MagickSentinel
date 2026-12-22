<#
.SYNOPSIS
    Builds, and optionally signs, the MagickVoice Sentinel MSI.

.DESCRIPTION
    Needs Windows, the Rust MSVC toolchain, the .NET SDK, and an OpenSSL to link
    statically (see README.md). Installs the pinned WiX itself. Asks nothing, so it runs
    the same on a desk and on a build server.

    Writes client\installer\out\Sentinel-<version>-x64.msi.

    The executables are signed before the MSI is built and the MSI after. An MSI's
    signature covers the package and not the files inside it.

.PARAMETER Version
    Three parts, e.g. 0.1.0. Defaults to the workspace version in client\Cargo.toml. MSI
    ignores a fourth part when it decides whether something is an upgrade.

.PARAMETER SkipCargo
    Package the executables that are already in client\target.

.PARAMETER SignToolPath
    Path to signtool.exe. Without it and CertificateThumbprint nothing is signed, which is
    fine for a test and not for anything a customer receives.

.PARAMETER CertificateThumbprint
    SHA-1 thumbprint of the code-signing certificate in the user's store.

.PARAMETER TimestampUrl
    RFC 3161 timestamp authority. Without a timestamp the signature expires with the
    certificate.
#>
[CmdletBinding()]
param(
    [string] $Version,
    [ValidateSet("release", "debug")]
    [string] $Configuration = "release",
    [string] $OutputDir,
    [switch] $SkipCargo,
    [string] $SignToolPath,
    [string] $CertificateThumbprint,
    [string] $TimestampUrl = "http://timestamp.digicert.com"
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# The last v4. v6 and later need a licence fee or an accepted EULA.
$WixVersion = "4.0.5"

$ClientDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if (-not $OutputDir) { $OutputDir = Join-Path $PSScriptRoot "out" }

if (-not $Version) {
    $cargoToml = Get-Content (Join-Path $ClientDir "Cargo.toml") -Raw
    if ($cargoToml -notmatch '(?m)^\s*version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"') {
        throw "Could not read the workspace version from Cargo.toml. Pass -Version."
    }
    $Version = $Matches[1]
}
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "Version '$Version' is not three numbers." }
if ([bool] $SignToolPath -ne [bool] $CertificateThumbprint) {
    throw "Signing needs both -SignToolPath and -CertificateThumbprint."
}
Write-Host "Building MagickVoice Sentinel $Version ($Configuration)" -ForegroundColor Cyan

# ------------------------------------------------------------------ 1. executables
if (-not $SkipCargo) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "cargo was not found. Install Rust from https://rustup.rs with the x86_64-pc-windows-msvc target."
    }
    if (-not $env:OPENSSL_DIR) {
        throw "OPENSSL_DIR is not set. SQLCipher links OpenSSL's libcrypto:`n    vcpkg install openssl:x64-windows-static`n    `$env:OPENSSL_DIR = '<vcpkg>\installed\x64-windows-static'"
    }
    # Without sqlcipher the spool would be plain SQLite and call audio would sit
    # unencrypted on the PC (spec 6.5, 12.3).
    $cargoArgs = @("build", "--locked", "--target", "x86_64-pc-windows-msvc",
                   "-p", "sentinel-agent", "-p", "sentinel-service",
                   "--features", "sentinel-core/sqlcipher")
    if ($Configuration -eq "release") { $cargoArgs += "--release" }
    Push-Location $ClientDir
    try {
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    } finally {
        Pop-Location
    }
}

$BinDir = Join-Path $ClientDir "target\x86_64-pc-windows-msvc\$Configuration"
$Executables = @("SentinelAgent.exe", "SentinelService.exe") | ForEach-Object { Join-Path $BinDir $_ }
foreach ($exe in $Executables) {
    if (-not (Test-Path $exe)) { throw "$exe does not exist." }
}

# ------------------------------------------------------------------ 2. signing
function Invoke-Sign([string[]] $Files) {
    if (-not $SignToolPath) {
        Write-Warning "Not signed: $($Files -join ', ')"
        return
    }
    & $SignToolPath sign /sha1 $CertificateThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 `
        /d "MagickVoice Sentinel" @Files
    if ($LASTEXITCODE -ne 0) { throw "signtool failed" }
}
Invoke-Sign $Executables

# ------------------------------------------------------------------ 3. WiX
# A copy of its own, so that another version on this machine neither matters nor changes.
$wixDir = Join-Path $PSScriptRoot "obj\wix-$WixVersion"
$wix = Join-Path $wixDir "wix.exe"
if (-not (Test-Path $wix)) {
    if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) {
        throw "dotnet was not found. Install the .NET SDK, 6 or later: https://dot.net"
    }
    & dotnet tool install wix --version $WixVersion --tool-path $wixDir
    if ($LASTEXITCODE -ne 0) { throw "could not install WiX $WixVersion" }
}
& $wix extension add -g "WixToolset.Util.wixext/$WixVersion"
if ($LASTEXITCODE -ne 0) { throw "could not install the WiX Util extension" }

# ------------------------------------------------------------------ 4. the package
New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$msi = Join-Path $OutputDir "Sentinel-$Version-x64.msi"
& $wix build (Join-Path $PSScriptRoot "Sentinel.wxs") `
    -arch x64 `
    -ext "WixToolset.Util.wixext/$WixVersion" `
    -d "ProductVersion=$Version" `
    -d "BinDir=$BinDir" `
    -pdbtype none `
    -out $msi
if ($LASTEXITCODE -ne 0) { throw "wix build failed" }

# Windows' own checks of the package. Reported and not fatal, because they need the
# Windows Installer service, which some build servers do not let a build use.
& $wix msi validate $msi
if ($LASTEXITCODE -ne 0) { Write-Warning "Windows Installer validation did not pass. See above." }

Invoke-Sign @($msi)

$global:LASTEXITCODE = 0
Write-Host "Built $msi" -ForegroundColor Green
