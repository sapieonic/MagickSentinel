<#
.SYNOPSIS
    Sets Windows' microphone switches every way that matters and checks that the agent's
    reading of them (sentinel-capture/src/consent.rs) is what Windows then does.

    For a throwaway machine that has been through setup-audio.ps1. TestCommand runs
    the_microphone_opens_unless_consent_says_it_is_denied and fails if it fails.
#>
param([Parameter(Mandatory)] [scriptblock] $TestCommand)
$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "This changes the machine's privacy settings. It is for CI." }

$store = "SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone"
$policy = "HKLM:\SOFTWARE\Policies\Microsoft\Windows\AppPrivacy"

function Set-Switches($case) {
    foreach ($hive in "HKLM", "HKCU") {
        foreach ($sub in "", "\NonPackaged") {
            $name = $hive + $sub
            $value = if ($case.Deny -contains $name) { "Deny" } else { "Allow" }
            $key = "${hive}:\$store$sub"
            if (-not (Test-Path $key)) { New-Item $key -Force | Out-Null }
            Set-ItemProperty $key Value $value
        }
    }
    Remove-ItemProperty $policy LetAppsAccessMicrophone -ErrorAction SilentlyContinue
    if ($null -ne $case.Policy) {
        if (-not (Test-Path $policy)) { New-Item $policy -Force | Out-Null }
        Set-ItemProperty $policy LetAppsAccessMicrophone $case.Policy -Type DWord
    }
    # It may remember what it read.
    Restart-Service camsvc -Force -ErrorAction Continue
    Start-Sleep 2
}

$cases = @(
    @{ Name = "all on" }
    @{ Name = "user: apps off"; Deny = "HKCU" }
    @{ Name = "user: desktop apps off"; Deny = "HKCU\NonPackaged" }
    @{ Name = "PC: off"; Deny = "HKLM" }
    @{ Name = "PC: desktop apps off"; Deny = "HKLM\NonPackaged" }
    @{ Name = "policy: force allow"; Policy = 1 }
    @{ Name = "policy: force deny"; Policy = 2 }
    @{ Name = "policy: force allow, user: both off"; Policy = 1; Deny = "HKCU", "HKCU\NonPackaged" }
    @{ Name = "policy: force allow, PC: off"; Policy = 1; Deny = "HKLM" }
    @{ Name = "policy: user decides, user: both off"; Policy = 0; Deny = "HKCU", "HKCU\NonPackaged" }
)
$wrong = 0
try {
    foreach ($case in $cases) {
        Set-Switches $case
        $said = & $TestCommand 2>&1 | Out-String
        $ok = $LASTEXITCODE -eq 0
        $line = ($said -split "`n" | Select-String "SWITCHES") -replace "^.*SWITCHES ", ""
        # A command that ran no test has shown nothing.
        if (-not $line) { $ok = $false }
        if (-not $ok) { $wrong += 1 }
        Write-Host "$(if ($ok) { "ok   " } else { "WRONG" }) $($case.Name): $line"
        if (-not $line) { Write-Host $said }
    }
} finally {
    Set-Switches @{}
}
exit $wrong
