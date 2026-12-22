<#
.SYNOPSIS
    The whole product on one machine: the MSI, the service, the agent and its widget, the
    real gateway and a real database, with scripted calls through all of it.

.DESCRIPTION
    Needs what setup-audio.ps1 installs, PostgreSQL's programs, Python, OpenSSL, and the
    programs in -Tools: call-rig, fake-call and gateway. For a throwaway machine: it
    trusts a certificate authority of its own and installs a service as SYSTEM.
#>
param(
    [Parameter(Mandatory)] [string] $Msi,
    [Parameter(Mandatory)] [string] $Tools,
    [Parameter(Mandatory)] [string] $Calibration,
    [Parameter(Mandatory)] [string] $Out
)

$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "Refusing to run outside CI. Set CI=1 if this machine is disposable." }
$repo = (Resolve-Path "$PSScriptRoot\..\..").Path
New-Item -ItemType Directory -Force $Out, "$Out\server", "$Out\calls" | Out-Null
$Msi, $Tools, $Calibration, $Out = ($Msi, $Tools, $Calibration, $Out | ForEach-Object { (Resolve-Path $_).Path })
$rig = "$Tools\call-rig.exe"
$server = "$Out\server"
# The gateway listens on every address. The sign-in stub does on one, and Windows takes two
# seconds to give up on ::1 before it tries another address of "localhost".
$base, $idp = "https://localhost:18443", "https://127.0.0.1:18000"
$user, $public = "sentinel-floor", "$env:PUBLIC\sentinel-ci"
$data = "$env:ProgramData\MagickVoice\Sentinel"
$script:failed = @()
$started = @()

function Check($what, $ok, $detail) {
    if ($ok) { Write-Host "  ok   $what" }
    else {
        Write-Host "  FAIL $what $(if ($null -ne $detail) { ": $detail" })"
        $script:failed += $what
    }
}
# Without named parameters, because PowerShell would take the program's -p for one of them.
function Run {
    $program, $rest = $args[0], @($args | Select-Object -Skip 1)
    & $program @rest 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE) { throw "$(Split-Path -Leaf $program) $($rest[0]) returned $LASTEXITCODE" }
}
function Start-Server($name, $program, [string[]] $arguments) {
    $p = Start-Process $program $arguments -PassThru -WindowStyle Hidden `
        -RedirectStandardOutput "$server\$name.$(Get-Random).out.log" `
        -RedirectStandardError "$server\$name.$(Get-Random).err.log"
    $script:started += $p
    $p
}
function Wait-For($seconds, [scriptblock] $condition) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.Elapsed.TotalSeconds -lt $seconds) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 250
    }
    $false
}
function Sql($query) { Run $psql -U postgres -h 127.0.0.1 -p 55432 -d sentinel -v ON_ERROR_STOP=1 -At -F "|" -c $query }
function Start-Gateway {
    $script:gateway = Start-Server "gateway" "$Tools\gateway.exe"
    if (-not (Wait-For 30 { try { (Invoke-WebRequest "$base/readyz" -TimeoutSec 5).StatusCode -eq 200 } catch { $script:why = $_; $false } })) {
        throw "the gateway is not ready: $script:why"
    }
}
function Stop-Gateway { Stop-Process -Id $script:gateway.Id -Force; $script:gateway.WaitForExit() }

# Calls the server knows of, oldest first, once there are $count of them and all have ended.
function Get-Calls($count, $seconds) {
    $all = "SELECT id, end_reason, duration_ms, capture_tier, status, coalesce(continues_call_id::text, ''),
        (SELECT count(*) FROM media_segments s WHERE s.call_id = c.id),
        (SELECT count(*) FROM media_segments s WHERE s.call_id = c.id AND s.foreign_audio)
        FROM calls c ORDER BY started_at"
    $script:calls = @()
    [void] (Wait-For $seconds {
        $script:calls = @(Sql $all | Where-Object { $_ } | ForEach-Object {
            $f = $_ -split "\|"
            [pscustomobject] @{ id = $f[0]; reason = $f[1]; ms = $f[2]; tier = $f[3]; status = $f[4]
                continues = $f[5]; segments = [int] $f[6]; foreign = [int] $f[7] }
        })
        $script:calls.Count -ge $count -and -not ($script:calls | Where-Object { -not $_.reason })
    })
    $script:calls
}
# Where the gateway put a call's audio.
function Get-CallDir($call) {
    $key = @(Sql "SELECT s3_key FROM media_segments WHERE call_id = '$($call.id)' ORDER BY channel, seq LIMIT 1")[0]
    Split-Path (Split-Path (Join-Path "$server\blobs" $key))
}
function Start-Call($name, [string[]] $steps) {
    New-Item -ItemType Directory -Force "$Out\calls\$name" | Out-Null
    Start-Process $rig (@("call", "--out", "`"$Out\calls\$name`"", "--calibration", "`"$Calibration`"") + $steps) `
        -PassThru -NoNewWindow
}
function Complete-Call($process) {
    if (-not $process.WaitForExit(180000)) { throw "the call did not finish" }
    if ($process.ExitCode) { throw "the call failed" }
}
function Check-Audio($name, $call) {
    & $rig uploaded (Get-CallDir $call) --truth "$Out\calls\$name" | Out-Host
    Check "$name`: what was uploaded is what was said" ($LASTEXITCODE -eq 0)
}
function Measure-Process($label, $name, $seconds, $limits) {
    & $rig mem --name $name --for $seconds --every 10 --label $label @limits | Out-Host
    Check "$label within limits" ($LASTEXITCODE -eq 0) "$limits"
}

try {
    Write-Host "== certificates"
    $openssl = "$env:ProgramFiles\OpenSSL\bin\openssl.exe", "$env:ProgramFiles\Git\mingw64\bin\openssl.exe" |
        Where-Object { Test-Path $_ } | Select-Object -First 1
    $env:PATH = "$(Split-Path $openssl);$env:PATH"
    $conf = "$server\openssl.cnf"
    # Its own, because not every build of openssl finds the one it was installed with.
    Set-Content $conf "[req]`ndistinguished_name=dn`n[dn]`n"
    $env:OPENSSL_CONF = $conf
    foreach ($ca in "root", "device-ca") {
        Run $openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -sha256 -days 800 -subj "/CN=Sentinel CI $ca" `
            -keyout "$server\$ca.key" -out "$server\$ca.pem" -addext "basicConstraints=critical,CA:TRUE" `
            -addext "keyUsage=critical,keyCertSign,cRLSign" | Out-Null
    }
    Set-Content "$server\san.cnf" "subjectAltName=DNS:localhost,IP:127.0.0.1`nextendedKeyUsage=serverAuth"
    Run $openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=localhost" -keyout "$server\tls.key" -out "$server\tls.csr" | Out-Null
    Run $openssl x509 -req -in "$server\tls.csr" -CA "$server\root.pem" -CAkey "$server\root.key" -days 2 -set_serial 1001 -extfile "$server\san.cnf" -out "$server\tls.pem" | Out-Null
    $root = [Security.Cryptography.X509Certificates.X509Certificate2]::CreateFromPem((Get-Content -Raw "$server\root.pem"))
    $store = [Security.Cryptography.X509Certificates.X509Store]::new("Root", "LocalMachine")
    $store.Open("ReadWrite"); $store.Add($root); $store.Close()

    Write-Host "== database"
    $pg = @($env:PGBIN, "$env:ProgramFiles\PostgreSQL\*\bin") | Where-Object { $_ } | ForEach-Object { Resolve-Path $_ -ErrorAction SilentlyContinue } | Select-Object -Last 1
    if (-not $pg) { throw "PostgreSQL is not installed" }
    # The image sets these for a server of its own.
    Remove-Item Env:PGDATA, Env:PGUSER, Env:PGPASSWORD, Env:PGPORT, Env:PGHOST -ErrorAction SilentlyContinue
    $psql = "$pg\psql.exe"
    Run "$pg\initdb.exe" -D "$server\pg" -U postgres --auth=trust -E UTF8 --locale=C | Select-Object -Last 1
    $extensions = Join-Path (Run "$pg\pg_config.exe" --sharedir) "extension"
    if (-not (Test-Path "$extensions\vector.control")) {
        # The stand-in the repository's own database tests use.
        $sql = (Get-Content -Raw "$repo\db\test\pgtest.sh") -replace "(?s)^.*<<'SQL'\r?\n(.*?)\r?\nSQL\r?\n.*$", '$1'
        if ($sql -notmatch "^CREATE TYPE vector") { throw "pgtest.sh no longer has the vector stub where it was" }
        Set-Content "$extensions\vector.control" "comment = 'stub'`ndefault_version = '0.0.0-stub'`nrelocatable = true"
        Set-Content "$extensions\vector--0.0.0-stub.sql" $sql
    }
    # Not -Wait, which waits for the server it leaves behind too.
    $p = Start-Process "$pg\pg_ctl.exe" "-D", "`"$server\pg`"", "-o", "`"-p 55432 -c listen_addresses=127.0.0.1`"", "-l", "`"$server\postgres.log`"", "-w", "start" -PassThru -WindowStyle Hidden
    if (-not $p.WaitForExit(60000)) { throw "PostgreSQL does not start" }
    Run "$pg\createdb.exe" -U postgres -h 127.0.0.1 -p 55432 sentinel
    Get-ChildItem "$repo\db\migrations\*.up.sql" | Sort-Object Name | ForEach-Object {
        Run $psql -U postgres -h 127.0.0.1 -p 55432 -d sentinel -v ON_ERROR_STOP=1 -q -f $_.FullName
    }
    Write-Host "  $(Sql 'SHOW server_version')"

    Write-Host "== gateway and sign-in"
    $settings = @{
        SENTINEL_DATABASE_URL = "postgres://sentinel_app@127.0.0.1:55432/sentinel?sslmode=disable"
        SENTINEL_ADDR = ":18443"; SENTINEL_ENV = "local"; SENTINEL_BLOB_DIR = "$server\blobs"
        SENTINEL_TLS_CERT = "$server\tls.pem"; SENTINEL_TLS_KEY = "$server\tls.key"
        SENTINEL_CLIENT_CA = "$server\device-ca.pem"; SENTINEL_CA_CERT = "$server\device-ca.pem"; SENTINEL_CA_KEY = "$server\device-ca.key"
        SENTINEL_GCP_PROJECT = "sentinel-smoke"; SENTINEL_IDP_API_KEY = "smoke-key"; SENTINEL_IDP_TENANT = "smoke-a"
        SENTINEL_OIDC_CLIENT_ID = "smoke-client"; SENTINEL_OIDC_CLIENT_SECRET = "smoke-secret"
        SENTINEL_OIDC_TOKEN_URL = "$idp/token"; SENTINEL_IDP_SIGNIN_URL = "$idp/signin"
        SENTINEL_IDP_SECURE_TOKEN_URL = "$idp/refresh"; SENTINEL_JWKS_URL = "$idp/jwks"
    }
    $settings.GetEnumerator() | ForEach-Object { Set-Item "Env:$($_.Key)" $_.Value }
    New-Item -ItemType Directory -Force "$server\blobs" | Out-Null
    [void] (Start-Server "idp" (Get-Command python).Source @("`"$PSScriptRoot\idp_tls.py`"", "`"$server\tls.pem`"", "`"$server\tls.key`"", "18000"))
    if (-not (Wait-For 30 { try { (Invoke-WebRequest "$idp/jwks" -TimeoutSec 5).StatusCode -eq 200 } catch { $script:why = $_; $false } })) { throw "the sign-in stub is not up: $script:why" }
    $tenant = Run "$Tools\gateway.exe" admin create-tenant --name CI --idp-tenant smoke-a | Select-Object -Last 1
    Run "$Tools\gateway.exe" admin create-team --tenant $tenant --name Floor | Out-Null
    Run "$Tools\gateway.exe" admin add-user --tenant $tenant --role agent --name Agent --email agent@a.test --team Floor | Out-Null
    # As a new customer has it, except that a long test must not be signed out.
    Set-Content "$server\policy.json" '{"idle_signout_minutes":1440}'
    Run "$Tools\gateway.exe" admin set-policy --tenant $tenant --json (Get-Content -Raw "$server\policy.json").Trim()
    # The tokens the stub signs carry no claims of ours, as in a deployment with one customer.
    $env:SENTINEL_TENANT_ID = $tenant
    $token = Run "$Tools\gateway.exe" admin enrollment-token --tenant $tenant | Select-Object -Last 1
    Start-Gateway
    if ($env:GITHUB_STEP_SUMMARY) {
        Add-Content $env:GITHUB_STEP_SUMMARY "### $((Get-CimInstance Win32_OperatingSystem).Caption)`n`n| | private working set, peak | private bytes, peak | CPU, one core | handles | threads |`n|---|---|---|---|---|---|"
    }

    Write-Host "== install"
    # A first-run page would come between the click and the sign-in.
    New-Item HKLM:\SOFTWARE\Policies\Microsoft\Edge -Force | Out-Null
    Set-ItemProperty HKLM:\SOFTWARE\Policies\Microsoft\Edge HideFirstRunExperience 1 -Type DWord
    $p = Start-Process msiexec "/i", "`"$Msi`"", "/qn", "/l*v", "`"$Out\install.msi.log`"", "APIBASEURL=$base", "ENROLLMENTTOKEN=$token",
        "OIDCAUTHORIZEENDPOINT=$idp/authorize", "OIDCCLIENTID=smoke-client", "TENANTHINT=smoke-a", "PORTALURL=https://portal.invalid" -PassThru -Wait
    if ($p.ExitCode) { throw "msiexec returned $($p.ExitCode)" }
    $config = Get-ItemProperty HKLM:\SOFTWARE\MagickVoice\Sentinel
    Check "the portal's address is in the registry" ($config.PortalUrl -eq "https://portal.invalid") $config.PortalUrl
    Check "the PC enrols by itself" (Wait-For 60 { (Sql "SELECT count(*) FROM devices WHERE status = 'active'") -eq 1 })
    Check "the used token is gone" (Wait-For 10 { -not (Get-ItemProperty HKLM:\SOFTWARE\MagickVoice\Sentinel\Enrollment).PSObject.Properties["Token"].Value })
    Run $rig token --name SentinelAgent.exe

    Write-Host "== as an ordinary user"
    # The runner's user is an administrator, and the people who use this are not. The
    # service leaves an agent that is already there alone, so this one stays.
    $password = "Aa1!" + [guid]::NewGuid().ToString("N")
    $secret = ConvertTo-SecureString $password -AsPlainText -Force
    New-LocalUser $user -Password $secret -PasswordNeverExpires | Out-Null
    Add-LocalGroupMember -SID S-1-5-32-545 -Member $user
    $as = [pscredential]::new("$env:COMPUTERNAME\$user", $secret)
    New-Item -ItemType Directory -Force $public | Out-Null
    Copy-Item $rig $public
    $p = Start-Process "$public\call-rig.exe" "pipe" -Credential $as -WorkingDirectory $public -PassThru -Wait -WindowStyle Hidden `
        -RedirectStandardOutput "$Out\pipe.txt" -RedirectStandardError "$Out\pipe-error.txt"
    Get-Content "$Out\pipe.txt", "$Out\pipe-error.txt" | Out-Host
    Check "may ask the service, and may not pose as it" ($p.ExitCode -eq 0)
    Stop-Service MagickVoiceSentinel
    Check "the service takes its agent with it" (Wait-For 15 { -not (Get-Process SentinelAgent -ErrorAction SilentlyContinue) })
    $agent = "$env:ProgramFiles\MagickVoice\Sentinel\SentinelAgent.exe"
    if (-not (Test-Path $agent)) { $agent = (Get-ChildItem "$env:ProgramFiles\MagickVoice" -Recurse -Filter SentinelAgent.exe)[0].FullName }
    # The user's switches in Settings, Privacy & security, Microphone. On Windows Server 2025
    # they are off for a new user; here they are off on every version, to begin with.
    $consent = "Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone"
    Write-Host "  microphone allowed on this PC: $((Get-ItemProperty "HKLM:\$consent").Value)"
    Set-Content "$public\consent.cmd" @"
@echo off
for %%k in ("HKCU\$consent" "HKCU\$consent\NonPackaged") do (
  reg query %%k /v Value
  reg add %%k /v Value /d %1 /f
) >> "$public\consent-%1.txt" 2>&1
"@
    icacls $public /grant "*S-1-5-32-545:(OI)(CI)M" | Out-Null
    function Set-Consent($value) {
        $env:CALL_RIG_PASSWORD = $password
        Run $rig start-as $user "cmd.exe /c `"$public\consent.cmd`" $value"
        Remove-Item Env:CALL_RIG_PASSWORD
        $done = Wait-For 10 { @(Get-Content "$public\consent-$value.txt" -ErrorAction SilentlyContinue | Select-String "successfully").Count -eq 2 }
        Get-Content "$public\consent-$value.txt" | Where-Object { $_ } | Out-Host
        if (-not $done) { throw "the user's microphone switches could not be set to $value" }
    }
    Set-Consent "Deny"
    $env:CALL_RIG_PASSWORD = $password
    Run $rig start-as $user "`"$agent`""
    Remove-Item Env:CALL_RIG_PASSWORD
    if (-not (Wait-For 10 { Get-Process SentinelAgent -ErrorAction SilentlyContinue })) { throw "the agent does not start for an ordinary user" }
    Start-Service MagickVoiceSentinel
    Start-Sleep 5
    Write-Host "  profiles: $((Get-ChildItem "$env:SystemDrive\Users").Name -join ', ')"
    $agents = @(Get-Process SentinelAgent -IncludeUserName)
    Check "one agent, and it is that user's" ($agents.Count -eq 1 -and $agents[0].UserName -like "*\$user") $agents.UserName
    Run $rig token --name SentinelAgent.exe
    Measure-Process "agent, signed out" "SentinelAgent.exe" 20 @("--max-private-ws", 15)

    Write-Host "== sign in, by the widget's button"
    Run $rig widget --click "Sign in" --for 60

    Write-Host "== Windows does not let applications use the microphone"
    Run $rig widget --wait "Windows does not let apps use the microphone" --for 60
    & "$PSScriptRoot\screenshot.ps1" "$Out\microphone-denied.png"
    & $rig widget --wait "Microphone settings" --for 1 | Out-Host
    Check "it offers the settings to change" ($LASTEXITCODE -eq 0)
    & $rig widget --wait "Listening for calls" --for 1 2>&1 | Out-Null
    Check "it does not say that it is listening" ($LASTEXITCODE -ne 0)
    Check "the server is told why" (Wait-For 45 {
        (Sql "SELECT count(*) FROM device_events WHERE kind = 'capture_error' AND detail = 'microphone_access_denied'") -ge 1 })
    Check "and that it is not recording" (Wait-For 45 { (Sql "SELECT last_capture_state FROM devices") -eq "BLOCKED" }) (Sql "SELECT last_capture_state FROM devices")
    Set-Consent "Allow"
    Run $rig widget --wait "Listening for calls" --for 15
    Check "the server hears that it is ready again" (Wait-For 45 { (Sql "SELECT last_capture_state FROM devices") -eq "IDLE" }) (Sql "SELECT last_capture_state FROM devices")
    Measure-Process "agent, idle, signed in" "SentinelAgent.exe" 60 @("--max-private-ws", 15, "--max-cpu", 0.5)
    Measure-Process "service, idle" "SentinelService.exe" 60 @("--max-private-ws", 10, "--max-cpu", 0.5)

    Write-Host "== a call that is hung up"
    $c = Start-Call "hangup" @("--talk", "8", "--hangup")
    Run $rig widget --wait "RECORDING" --for 15
    & "$PSScriptRoot\screenshot.ps1" "$Out\recording.png"
    Complete-Call $c
    $calls = @(Get-Calls 1 30)
    Check "one call, ended by hanging up, from tier A" ($calls.Count -eq 1 -and $calls[0].reason -eq "hangup" -and $calls[0].tier -eq "A") ($calls | Out-String)
    if ($calls) { Check-Audio "hangup" $calls[0] }

    Write-Host "== a call that falls silent, and goes on"
    Complete-Call (Start-Call "silence" @("--talk", "6", "--quiet", "13", "--talk", "5", "--hangup"))
    $calls = @(Get-Calls 3 30)
    Check "two records, silence then hangup" (($calls | Select-Object -Skip 1).reason -join "," -eq "silence,hangup") ($calls | Out-String)
    if ($calls.Count -ge 3) {
        Check "the second continues the first" ($calls[2].continues -eq $calls[1].id) $calls[2].continues
        Check "the first starts something new" ($calls[1].continues -eq "") $calls[1].continues
        Check-Audio "silence" $calls[1]
        Check-Audio "silence" $calls[2]
    }

    Write-Host "== a long call"
    $c = Start-Call "long" @("--talk", "50", "--hangup")
    Start-Sleep 10
    Measure-Process "agent, in a call" "SentinelAgent.exe" 30 @("--max-private-ws", 25)
    Complete-Call $c
    $calls = @(Get-Calls 4 30)
    Check "recorded whole" ($calls.Count -eq 4 -and $calls[3].segments -ge 100) ($calls | Select-Object -Last 1 | Out-String)
    if ($calls.Count -ge 4) { Check-Audio "long" $calls[3] }

    Write-Host "== the server goes away during a call"
    $c = Start-Call "outage" @("--talk", "24", "--hangup")
    Start-Sleep 8
    Stop-Gateway
    Run $rig widget --wait "RECORDING" --for 1
    Complete-Call $c
    Start-Sleep 5
    Start-Gateway
    $calls = @(Get-Calls 5 90)
    Check "the call arrives once it is back" ($calls.Count -eq 5 -and $calls[4].reason -eq "hangup") ($calls | Select-Object -Last 1 | Out-String)
    if ($calls.Count -ge 5) { Check-Audio "outage" $calls[4] }

    Write-Host "== two calls 6 s apart, the microphone never released"
    Complete-Call (Start-Call "close" @("--talk", "6", "--pause", "6", "--far", "2", "--talk", "5", "--hangup"))
    $calls = @(Get-Calls 7 30)
    $two = @($calls | Select-Object -Skip 5)
    Check "two records" ($two.Count -eq 2 -and -not ($two | Where-Object reason -ne "hangup")) ($two | Out-String)
    Check "not linked" (-not ($two | Where-Object continues))

    Write-Host "== twenty more"
    $steps = 1..20 | ForEach-Object { "--talk", "3", "--hangup", "--idle", "5" }
    Complete-Call (Start-Call "twenty" $steps)
    $calls = @(Get-Calls 27 60)
    Check "each one is recorded, none twice" ($calls.Count -eq 27) $calls.Count
    Check "every one ended by hanging up" (-not ($calls | Select-Object -Skip 7 | Where-Object reason -ne "hangup"))
    Check "none linked to another" (-not ($calls | Select-Object -Skip 7 | Where-Object continues))
    Measure-Process "agent, idle after $($calls.Count) calls" "SentinelAgent.exe" 60 @("--max-private-ws", 15, "--max-cpu", 0.5)
    Measure-Process "service after $($calls.Count) calls" "SentinelService.exe" 20 @("--max-private-ws", 10)

    Write-Host "== uninstall"
    $p = Start-Process msiexec "/x", "`"$Msi`"", "/qn", "/l*v", "`"$Out\uninstall.msi.log`"" -PassThru -Wait
    Check "uninstalls" ($p.ExitCode -eq 0) $p.ExitCode
    Check "nothing is left running" (Wait-For 15 { -not (Get-Process SentinelAgent, SentinelService -ErrorAction SilentlyContinue) })
}
catch {
    $script:failed += "stopped: $_"
    Write-Host "  FAIL $_"
    Write-Host $_.ScriptStackTrace
}
finally {
    if ($script:failed) {
        try {
            & "$PSScriptRoot\screenshot.ps1" "$Out\failure.png"
            & $rig widget --for 1 | Out-Host
        }
        catch { Write-Host "no picture of it: $_" }
        $logs = @(Get-ChildItem "$data\logs", "$env:LOCALAPPDATA\MagickVoice\Sentinel", "$env:SystemDrive\Users\$user*\AppData\Local\MagickVoice" -Recurse -Filter *.log -ErrorAction SilentlyContinue) +
            @(Get-ChildItem $server -Filter *.log)
        foreach ($log in $logs) {
            # Its length in the directory is out of date while something still writes to it.
            $lines = @(Get-Content $log.FullName -Tail 60)
            if (-not $lines) { continue }
            Write-Host "::group::$($log.FullName)"
            $lines | ForEach-Object { Write-Host $_ }
            Write-Host "::endgroup::"
        }
    }
    $started | Where-Object { -not $_.HasExited } | ForEach-Object { Stop-Process -Id $_.Id -Force }
    if ($pg) { Start-Process "$pg\pg_ctl.exe" "-D", "`"$server\pg`"", "-m", "immediate", "stop" -Wait -WindowStyle Hidden }
    # The private keys and the database are not for the artifact.
    Remove-Item "$server\pg", "$server\*.key" -Recurse -Force -ErrorAction SilentlyContinue
}
if ($script:failed) { throw "failed: $($script:failed -join '; ')" }
Write-Host "system test passed"
