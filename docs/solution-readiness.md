# Solution readiness

What has been shown to work, what has not, and what is left before a first pilot and
before a bank. The evidence is named, so that each line can be checked.

## In one paragraph

The desktop client installs on real Windows, signs in, finds a call in a desktop
application or a browser by itself, records both sides, ends the record after ten seconds
of silence on the microphone, and uploads to the real gateway. The servers run together in
containers and turn such a call into a transcript and findings. That is enough for a
**small, supervised pilot on a Hindi or English floor**. It is not enough for a rollout:
nothing has met a real dialer, a real headset, Windows 10 or 11, Google sign-in, or a real
speech provider.

## What has been shown

**On real Windows** (`.github/workflows/windows-e2e.yml`, on Server 2022 and 2025, for every
pull request and push to `main` that changes the client, the gateway or the database schema;
`client/e2e/README.md` describes it):

| | |
|---|---|
| Detection | a call in a desktop application, Chrome or Edge is found within 0.3 s; dictation and video are not calls |
| Silence | the record ends 10.0 to 10.1 s after the microphone goes quiet, also with a quiet voice from the next desk |
| Hangup | the record ends within 3.3 s |
| Continuation | the agent speaking again opens a second record that names the first |
| Two sides | the right voice on each channel, within 30 ms of each other, on tier A and tier B |
| The product | MSI, service, enrolment, mutual TLS, sign-in button, 27 calls through the real gateway to PostgreSQL, each stored once, one of them across a gateway outage |
| Ordinary user | the agent ran without administrator rights and could not pose as the service |
| Installer | install, reconfigure, upgrade, refused downgrade, uninstall |

| Peak memory (private working set) and CPU (of one core) | |
|---|---|
| Agent, nobody signed in | 2 MB |
| Agent, waiting for a call | 6 MB, under 0.1 % |
| Agent, in a call | 4 MB, under 2 % |
| Service | 1 MB |

**On Linux** (`deploy/smoke/run.sh`): the whole server stack in containers, with stand-ins
for Google sign-in, speech-to-text and the language models. Enrolment, ingest, restarts of
each part in the middle of a call, findings, and one customer unable to see another's data.

Both halves were also reviewed by reviewers who had not written them. What they found is
fixed, or is below.

## What has not been shown

- **Windows 10 and 11.** The rig runs on Windows Server. Server 2025 is built from the same
  release as Windows 11 24H2, which is a good sign and not a test. Tier B was forced there;
  it has not run on Windows 10 itself.
- **Real dialers, headsets and slow PCs.** The rig has virtual audio devices and its own
  calling application and web page. Bluetooth headsets, which change their device when a
  microphone opens, have never been tried.
- **Sleep and resume, unplugging a headset during a call, and a full shift.** Tested in
  simulation only.
- **Google sign-in, any speech provider, any language model.** Only stand-ins.
- **A signed package, SmartScreen, and endpoint protection.**

## Known limits

1. **Browser dialers that never release the microphone.** With echo cancellation on, which
   is the default, a browser keeps playing silence between calls, and nothing the client can
   see tells one call from the next. Two calls less than ten seconds apart become one
   record. Further apart they are separate, but may be linked as one conversation, and then
   the second is not checked for an introduction. On tier B, music played on the headset
   between such calls is taken for the call as well. Desktop dialers, and pages that release
   the microphone after each call, are not affected. An identifier from the dialer would
   settle it.
2. **A dialer that releases the microphone on mute** ends the record after three seconds,
   and what the borrower says while muted is not recorded.
3. **Loud neighbours.** Speech much quieter than the agent's own does not keep a record open.
   Speech nearly as loud does, on a laptop's own microphone for instance.
4. **Any application means any application.** A private call on that PC is recorded too,
   unless the policy names the applications to record (`softphone.detection: configured`).
5. **Findings need a person.** The default word lists raise critical findings on ordinary
   sentences, and know Hindi and English only. See "Before the first findings" in
   [deployment-server.md](deployment-server.md).
6. **Not built:** the borrower account of a call (so repeated contact is not assessed), the
   evidence export, collection of desktop logs (`/v1/telemetry/otlp` has no route; leave
   `TELEMETRYENABLED=0`), and a web proxy between desktop and gateway.

## Before the first pilot PC

1. The server on a VM, with its certificate, Google project and a speech key:
   [deployment-server.md](deployment-server.md).
2. `sentinel-probe.exe` on one floor PC with the real dialer and headset. It records nothing
   unless asked and sends nothing; it prints what the agent would do.
3. The package installed on that PC by an administrator, and one call followed all the way to
   the portal.
4. Microphone access allowed for desktop applications, by group policy if there is one
   ([deployment.md](deployment.md)).
5. The judge switched on, or the word lists corrected, and somebody named who reviews each
   finding before anybody acts on it.
6. The endpoint protection conversation started.

## Before a bank

- **Signing.** An EV certificate, and a release through `.github/workflows/release.yml`,
  which has never run.
- **Data residency, OPEN-4.** The default speech provider is a global Google endpoint, so
  borrower audio leaves India. `SENTINEL_ASR_PROVIDER=sarvam` or `whisper` changes that; the
  bank's answer has to be in writing.
- **Retention, OPEN-6.** The purge works and defaults to a dry run. Its periods are
  placeholders.
- **Coverage, OPEN-7.** "All calls are monitored" can only be shown against the dialer's own
  export, whose format nobody has supplied.
- **Agent audio replay, OPEN-3.** Off by default. The policy answer is missing.
- **Endpoint protection.** The agent behaves like spyware, as `docs/deployment.md` explains.
  Two to six weeks per vendor is normal.

## What "done" would look like

1. A tagged commit produces a signed MSI, and its tier C acceptance test passes on a real
   Windows from before 1903.
2. That MSI installs on a floor desktop, enrols itself and records a real call, which appears
   in the portal with a transcript and findings, without anyone touching the machine again.
3. Grafana shows that call, and a capture failure raises an alert before anyone notices.
4. Five full shifts on ten machines with no quarantine, and no gap the dialer's records
   cannot explain.
5. Every OPEN decision is answered in writing, or accepted as a risk by someone who may.
