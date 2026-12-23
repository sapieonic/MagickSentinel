<#
.SYNOPSIS
    Installs the MSI, reconfigures it, upgrades it and removes it, checking the machine
    after each. For a throwaway Windows machine: it installs a service as SYSTEM.

.PARAMETER Upgrade
    The same product with a higher version.
#>
param(
    [Parameter(Mandatory)] [string] $Msi,
    [Parameter(Mandatory)] [string] $Upgrade,
    [Parameter(Mandatory)] [string] $Out
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force $Out | Out-Null
$Msi, $Upgrade, $Out = ($Msi, $Upgrade, $Out | ForEach-Object { (Resolve-Path $_).Path })
$service = "MagickVoiceSentinel"
$key = "HKLM:\SOFTWARE\MagickVoice\Sentinel"
$data = "$env:ProgramData\MagickVoice\Sentinel"
$bin = "$env:ProgramFiles\MagickVoice\Sentinel"
$script:failed = 0

function Check($what, $ok, $detail) {
    if ($ok) { Write-Host "  ok   $what" }
    else { Write-Host "  FAIL $what $(if ($null -ne $detail) { ": $detail" })"; $script:failed++ }
}
function Msiexec($name, [string[]] $arguments) {
    $log = Join-Path $Out "$name.msi.log"
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $p = Start-Process msiexec ($arguments + "/qn", "/l*v", "`"$log`"") -PassThru
    if (-not $p.WaitForExit(180000)) { $p.Kill(); throw "${name}: msiexec did not finish in 3 minutes" }
    Write-Host ("== {0}: msiexec returned {1} after {2:n1} s" -f $name, $p.ExitCode, $watch.Elapsed.TotalSeconds)
    if ($p.ExitCode -notin 0, 3010) {
        # Windows Installer writes this just after the action that failed.
        Select-String "return value 3" $log -Context 12, 0 | Select-Object -First 1 | Out-String | Write-Host
    }
    $p.ExitCode
}
function Wait-For($seconds, [scriptblock] $condition) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.Elapsed.TotalSeconds -lt $seconds) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 250
    }
    $false
}
function Agent { Get-Process SentinelAgent -IncludeUserName -ErrorAction SilentlyContinue }
function Settings { Get-ItemProperty $key }
function Products {
    @(Get-ItemProperty HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\* -ErrorAction SilentlyContinue |
        Where-Object { $_.PSObject.Properties["DisplayName"] -and $_.DisplayName -eq "MagickVoice Sentinel" })
}
function Check-Running {
    Check "the service is running" ((Get-Service $service -ErrorAction SilentlyContinue).Status -eq "Running")
    $watch = [Diagnostics.Stopwatch]::StartNew()
    Check "the agent is running" (Wait-For 30 { Agent }) "no SentinelAgent.exe after 30 s"
    $a = Agent
    if ($a) {
        Write-Host ("       agent after {0:n1} s: pid {1}, session {2}, {3}" -f
            $watch.Elapsed.TotalSeconds, $a.Id, $a.SessionId, $a.UserName)
        Check "one agent, in this session, as its user" `
            (@($a).Count -eq 1 -and $a.SessionId -eq (Get-Process -Id $PID).SessionId -and $a.UserName -like "*\$env:USERNAME")
    }
}

# ---------------------------------------------------------------- which Windows
# The package's own conditions, asked about machines this is not. Windows Installer
# evaluates them, so this is what it would decide there.
$installer = New-Object -ComObject WindowsInstaller.Installer
# PowerShell cannot see all of this interface by itself.
function Com($object, $kind, $name, $arguments) {
    [__ComObject].InvokeMember($name, $kind, $null, $object, $arguments)
}
$db = Com $installer InvokeMethod OpenDatabase @($Msi, 0)
$view = Com $db InvokeMethod OpenView @('SELECT `Condition` FROM `LaunchCondition`')
Com $view InvokeMethod Execute $null
$conditions = while ($row = Com $view InvokeMethod Fetch $null) { Com $row GetProperty StringData @(1) }
Com $view InvokeMethod Close $null
$session = $installer.OpenPackage($Msi, 1)
Check "the package has conditions" (@($conditions).Count -ge 2) $conditions
foreach ($case in @("9600", "AMD64", $false), @("10240", "AMD64", $false), @("17763", "AMD64", $false),
    @("18361", "AMD64", $false), @("", "AMD64", $false), @("22631", "ARM64", $false),
    @("18362", "AMD64", $true), @("19045", "AMD64", $true), @("26100", "AMD64", $true)) {
    $build, $arch, $expected = $case
    $session.Property("SENTINELBUILD") = $build
    $session.Property("SENTINELPROCARCH") = $arch
    $allowed = -not ($conditions | Where-Object { $session.EvaluateCondition($_) -ne 1 })
    Check "build '$build' on $arch is $(if ($expected) { "accepted" } else { "refused" })" ($allowed -eq $expected)
}
# Windows Installer allows one session at a time, and an open one blocks what follows.
foreach ($object in $session, $view, $db) { [void] [Runtime.InteropServices.Marshal]::FinalReleaseComObject($object) }
$session = $view = $db = $row = $null
[GC]::Collect(); [GC]::WaitForPendingFinalizers()

# ---------------------------------------------------------------- install
$code = Msiexec "install" "/i", "`"$Msi`""
if ($code -ne 0) { throw "it does not install" }
Check-Running
Check "starts with Windows, not delayed" `
    ((Get-CimInstance Win32_Service -Filter "Name='$service'") | ForEach-Object { $_.StartMode -eq "Auto" -and -not $_.DelayedAutoStart })
sc.exe qfailure $service | Out-Host
Settings | Select-Object InstalledVersion, ApiBaseUrl, TelemetryEnabled | Format-List | Out-Host
Check "one entry in Apps & features" ((Products).Count -eq 1)
foreach ($dir in ".", "device", "logs", "dumps", "staging") {
    $path = Join-Path $data $dir
    if (Test-Path $path) { Write-Host "       $dir  $((Get-Acl $path).Sddl)" } else { Check "$path exists" $false }
}
$staging = (Get-Acl "$data\staging").Sddl
Check "staging is closed to users" ($staging -notmatch ";;;(BU|WD|AU|IU)\)") $staging
$secret = (Get-Acl "$key\Enrollment").Sddl
Check "the enrollment key is closed to users" ($secret -notmatch ";;;(BU|WD|AU|IU)\)") $secret

$before = (Agent).Id
Stop-Process -Id $before -Force
$watch = [Diagnostics.Stopwatch]::StartNew()
Check "an agent that dies is replaced" (Wait-For 60 { $a = Agent; $a -and $a.Id -ne $before })
Write-Host ("       after {0:n1} s" -f $watch.Elapsed.TotalSeconds)

Start-Sleep 20
$s = Get-Process SentinelService
$cpu = $s.TotalProcessorTime.TotalMilliseconds
Start-Sleep 20
$s.Refresh()
$ws = (Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter "Name='SentinelService'").WorkingSetPrivate
Write-Host ("       service: private working set {0:n1} MB, working set {1:n1} MB, private {2:n1} MB, {3} ms of CPU in 20 s" -f
    ($ws / 1MB), ($s.WorkingSet64 / 1MB), ($s.PrivateMemorySize64 / 1MB), ($s.TotalProcessorTime.TotalMilliseconds - $cpu))
Check "the service idles within 10 MB of private working set" ($ws -le 10MB) $ws

# ---------------------------------------------------------------- change settings
# .invalid never resolves, so nothing here can reach a real server.
$token = "test-token-$([guid]::NewGuid().ToString('N'))"
$changed = Msiexec "reconfigure" "/i", "`"$Msi`"", "REINSTALL=ALL", "REINSTALLMODE=omus",
    "APIBASEURL=https://gateway.invalid", "TENANTHINT=tenant-1", "PORTALURL=https://portal.invalid", "ENROLLMENTTOKEN=$token"
Check "accepts new settings" ($changed -eq 0)
Check "they are in the registry" ((Settings).ApiBaseUrl -eq "https://gateway.invalid" -and (Settings).TenantHint -eq "tenant-1" -and (Settings).PortalUrl -eq "https://portal.invalid")
Check "the token reached the service's key" ((Get-ItemProperty "$key\Enrollment").Token -eq $token)
# Hidden="yes" keeps a property out of the log, not the registry value it is written to.
# The installer's README says so; the token is of no use once the PC has enrolled.
Select-String $token "$Out\reconfigure.msi.log" -SimpleMatch |
    ForEach-Object { Write-Host "       the installer's log has the token: $($_.Line)" }
Check-Running
Check "accepts one more setting" ((Msiexec "reconfigure-one" "/i", "`"$Msi`"", "REINSTALL=ALL", "REINSTALLMODE=omus", "OIDCCLIENTID=client-1") -eq 0)
Check "and remembers the others" ((Settings).ApiBaseUrl -eq "https://gateway.invalid" -and (Settings).OidcClientId -eq "client-1" -and (Settings).PortalUrl -eq "https://portal.invalid")

# ---------------------------------------------------------------- upgrade
$old = (Settings).InstalledVersion
Check "the agent has its spool" (Test-Path "$data\spool.db")
Check "upgrades" ((Msiexec "upgrade" "/i", "`"$Upgrade`"") -eq 0)
Check "to the new version" ((Settings).InstalledVersion -ne $old) (Settings).InstalledVersion
Check "keeping its settings" ((Settings).ApiBaseUrl -eq "https://gateway.invalid" -and (Settings).PortalUrl -eq "https://portal.invalid" -and (Settings).OidcClientId -eq "client-1")
Check "leaving one entry in Apps & features" ((Products).Count -eq 1) (Products).Count
Check-Running
Check "refuses to go back" ((Msiexec "downgrade" "/i", "`"$Msi`"") -eq 1603)
Check-Running

# ---------------------------------------------------------------- uninstall
Copy-Item "$data\logs" "$Out\logs" -Recurse -Force
Check "uninstalls" ((Msiexec "uninstall" "/x", "`"$Upgrade`"") -eq 0)
Check "no service" (-not (Get-Service $service -ErrorAction SilentlyContinue))
Check "no processes" (Wait-For 15 { -not (Get-Process SentinelAgent, SentinelService -ErrorAction SilentlyContinue) })
Check "no program files" (-not (Test-Path $bin))
Check "no settings" (-not (Test-Path $key)) (Get-ChildItem $key -Recurse -ErrorAction SilentlyContinue)
Check "no entry in Apps & features" ((Products).Count -eq 0)
Check "no logs, dumps or staging" (-not (Test-Path "$data\logs", "$data\dumps", "$data\staging" | Where-Object { $_ }))
Check "the spool and the device key are left" ((Test-Path "$data\spool.db") -and (Test-Path "$data\device"))
Get-ChildItem $data -Recurse | ForEach-Object { Write-Host "       left: $($_.FullName)" }

Write-Host "service log:"
Get-Content "$Out\logs\service.log" -Tail 40 -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "    $_" }
if ($script:failed) { throw "$($script:failed) checks failed" }
Write-Host "installer test passed"
