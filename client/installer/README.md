# MagickVoice Sentinel installer

Builds a per-machine x64 MSI: two executables, a Windows service, and the deployment's
settings.

| File | What it is |
|---|---|
| `Sentinel.wxs` | The package |
| `build.ps1` | The build: cargo, sign, WiX, sign |
| `Sentinel.wixproj` | The same package for Visual Studio or `dotnet build` |

## Building

On Windows, with Rust (`x86_64-pc-windows-msvc`), the .NET SDK, and a static OpenSSL for
SQLCipher:

```powershell
vcpkg install openssl:x64-windows-static
$env:OPENSSL_DIR = "$env:VCPKG_INSTALLATION_ROOT\installed\x64-windows-static"
client\installer\build.ps1
```

That writes `client\installer\out\Sentinel-<version>-x64.msi`. It asks nothing, takes the
version from `client\Cargo.toml` unless given `-Version`, and installs its own copy of
WiX 4.0.5 under `obj\`. WiX 6 and later need a licence fee or an accepted EULA.

`-SkipCargo` packages the executables already in `client\target`. Without the signing
parameters the MSI is unsigned, which is fine for a test and not for anything a customer
receives.

## Signing

Spec 12.1 requires an EV certificate on **all binaries and the MSI**. `build.ps1`
signs in two passes, and the order matters: an MSI's signature covers the package
file, not the files inside it, so signing only the MSI leaves two unsigned
executables on disk. Both passes use SHA-256 file digests and an RFC 3161 timestamp;
without the timestamp every signature expires with the certificate.

An EV certificate lives on a hardware token or in a cloud HSM. On a build agent that
means either an attended build with the token present, or a KSP-backed signing
service (Azure Trusted Signing, DigiCert KeyLocker). `-CertificateThumbprint` works
for both — the thumbprint selects the certificate; where the private key lives is the
KSP's problem.

Verify before shipping:

```powershell
Get-AuthenticodeSignature .\out\Sentinel-0.1.0-x64.msi | Format-List
```

## Installing

**By hand:** double-click the MSI and accept the administrator prompt. There is a progress
bar and no questions. Without the settings below the service and the widget start, and the
widget says what is missing.

**With settings**, from an elevated prompt or from SCCM or Intune:

```
msiexec /i Sentinel-0.1.0-x64.msi /qn /l*v %TEMP%\sentinel-install.log ^
        APIBASEURL=https://<the gateway> ^
        OIDCAUTHORIZEENDPOINT=<the IdP's authorize URL> ^
        OIDCCLIENTID=<the desktop app's public OAuth client id> ^
        TENANTHINT=<tenant id> ^
        ENROLLMENTTOKEN=<single-use token from the portal>
```

The widget appears within seconds in every session that is signed in. No restart and no
new logon is needed.

| Property | Needed | What it sets |
|---|---|---|
| `APIBASEURL` | yes, for your own server | Gateway base URL. Everything else is derived from it. Defaults to `https://api.sentinel.magickvoice.com`. |
| `ENROLLMENTTOKEN` | to upload | Single use, valid 24 hours. Exchanged for the device certificate. |
| `OIDCAUTHORIZEENDPOINT` | to sign in | The IdP's authorize URL. Must be `https`. |
| `OIDCCLIENTID` | to sign in | The desktop app's **public** OAuth client id. There is no client secret; PKCE replaces it (RFC 8252). |
| `TENANTHINT` | recommended | Tenant id, used as the Identity Platform tenant when `OIDCTENANT` is absent. |
| `OIDCTENANT` | optional | Identity Platform tenant, sent as `tenantId`. |
| `OIDCTOKENENDPOINT` | rarely | Replaces the gateway's `{APIBASEURL}/v1/oauth/token`. |
| `PORTALURL` | rarely | Where the widget's *Open portal* goes. Defaults to the origin of `APIBASEURL`, which is where the gateway serves the portal. |
| `TELEMETRYENABLED` | optional, `0` | `1` turns on OTLP export, relayed by the gateway. |
| `TELEMETRYENDPOINT` | development only | Sends OTLP straight to a collector: a second egress from the desktop. The client logs a warning. |

The gateway's certificate has to be trusted by Windows on the PC. For a private CA, deploy
its root to the machine's Trusted Root store first.

### Changing a setting later

Only what you name changes; every other setting is remembered. The same is true of an
upgrade.

```
msiexec /i Sentinel-0.1.0-x64.msi /qn REINSTALL=ALL REINSTALLMODE=omus APIBASEURL=https://<new>
```

A setting cannot be blanked this way. For that, edit
`HKLM\SOFTWARE\MagickVoice\Sentinel` and restart the service. The enrollment token is the
one value that is not remembered: if the PC had not enrolled yet, pass it again.

### Upgrading

`msiexec /i` the new MSI. The service asks each agent to close the call it is recording,
waits up to ten seconds, and is replaced. A silent install never restarts the PC by
itself; it returns 3010 if a restart is needed.

### Detection rule

`HKLM\SOFTWARE\MagickVoice\Sentinel\InstalledVersion`, a string equal to the version.

### Uninstalling

```
msiexec /x Sentinel-0.1.0-x64.msi /qn
```

This removes the programs, the service, the settings, the logs, the crash dumps and
anything staged. It leaves `spool.db*` and `device\` in
`%PROGRAMDATA%\MagickVoice\Sentinel`: the spool may hold calls that were never uploaded,
and the key that decrypts it is in `device\`. A later install carries on with both.

To retire a PC, first check in the portal that its last calls arrived, then uninstall and
delete the folder.

### When nothing is recorded

| Look at | For |
|---|---|
| The widget | It says why it is not recording. *Windows does not let apps use the microphone* is a setting of each user, which the installer does not touch |
| `%PROGRAMDATA%\MagickVoice\Sentinel\logs\service.log` | Enrollment, agents starting and stopping |
| `sc query MagickVoiceSentinel` | Whether the service is running |

`SENTINEL_LOG=debug` as a machine environment variable, and a restart of the PC, makes the
log say more.

## The enrollment token

It is written to `HKLM\SOFTWARE\MagickVoice\Sentinel\Enrollment\Token`, in a key that only
`SYSTEM` and `Administrators` can read. The service exchanges it for a device certificate
and then deletes it.

`MsiHiddenProperties` keeps it out of the parts of the verbose log that list properties and
the command line, but not out of the line for the registry value it is written to. Treat a
log made with `/l*v` as holding the token until the PC has enrolled.

It is not passed to the service on a command line, because every user can read those. It is
deleted after the exchange and not before, so that a gateway that was unreachable, or has
no certificate authority yet (`503 no_ca`), is tried again: within half a minute at first,
then less often, up to every half hour.

## The data folder

`%PROGRAMDATA%\MagickVoice\Sentinel` is created by the service, which sets its permissions
on every start. `client/sentinel-service/src/windows/storage.rs` has the table and the
reasons. In short: every user can change the spool, because it outlives a shift change;
users can read `device\` and not change it; they have no access to `staging\`.

An agent can therefore delete their own spooled audio. That is deliberate (spec 6.8:
detect tampering and report it). It shows up as a coverage gap against the dialer's
records.

## Certificate renewal

Device certificates are issued for a year and renewed with 30 days left (spec 7.2).
There is no renewal endpoint in `contracts/openapi.yaml`, so renewal is re-enrollment:
the service sends the same `POST /v1/devices/enroll` with a **fresh** single-use token.

Because the CSR is built against the same CNG key — the key's name is stable across
renewals — the machine keeps one identity. A renewal that fails leaves the existing
certificate in place and still valid, which is what the 30-day window is for.

To renew a machine, write a fresh token to
`%PROGRAMDATA%\MagickVoice\Sentinel\device\renewal-token` (that directory is
`Users`-read-only, so this needs an administrator or the MDM agent) and let the service
pick it up on its next credential check, which runs at start-up and every six hours.
The file is deleted once the exchange succeeds. Restart the service to have it looked at
now.

A machine cannot renew itself unattended, deliberately. Minting a token is
`POST /v1/admin/enrollment-tokens`, which requires the `manage_fleet` capability: a
device that could re-certify itself forever is a device a revocation cannot stop.

---

## The tier gate

Spec section 3: tier C is Windows 8.1, Windows 10 before 1903 (build 18362), x86, and
ARM64, and the installer MUST block all of them. The package does this:

| Tier C case | How it is blocked |
|---|---|
| x86 | The package is x64. Windows refuses it with its own message before any condition runs. |
| ARM64 | `PROCESSOR_ARCHITECTURE` registry search plus a launch condition. ARM64 runs x64 binaries under emulation, so the package would otherwise install and never capture. |
| Windows 8.1 | `CurrentBuildNumber` in the registry is 9600, below 18362. |
| Windows 10 < 1903 | `CurrentBuildNumber` is below 18362. |

The condition is `SENTINELBUILD >= 18362`. Three things about it were measured on Windows
Server 2022 and 2025, and `client/e2e/installer-test.ps1` checks them on every run:

- The number must stay unquoted. Windows Installer compares a property made of digits with
  an unquoted number numerically. Quoted, it compares text, and `"9600" >= "18362"` is
  true.
- `VersionNT` is no use: it is `603` on every Windows since 8.1.
- `FileSearch/@MinVersion` on `kernel32.dll` is no use either, although the file's version
  is `10.0.<build>`. Windows Installer sees an older one: a minimum of 6.2 is found, and
  one of 10.0 never is. The package used this once, and refused to install anywhere.

`client/sentinel-capture/src/tier.rs` is the authority for the support matrix. The
installer only blocks tier C; the service decides between A and B on every start, because
a Windows upgrade changes the answer.

### Acceptance test

Run before every release, on a Windows 8.1 or pre-1903 Windows 10 VM:

```
msiexec /i Sentinel-x.y.z-x64.msi /qn /l*v tierc.log
```

The install must fail with the tier message and roll back cleanly. A tier C install
that succeeds produces a service that runs, reports healthy, and never captures a
call — which is worse than no install at all, because the fleet view says the machine
is covered.

---

## What the package does not do

- **No `Run` key for the agent.** The service starts it in every signed-in session. A user
  can delete a `Run` key.
- **No WebView2, no .NET, no Visual C++ runtime.** The widget is a native window.
- **No EDR exclusions.** Those are set in the customer's console. Start that conversation
  in Phase 0: audio capture, an upload and a window that is not in the taskbar look like a
  keylogger to endpoint protection (spec 18).
