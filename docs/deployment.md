# Deploying the Sentinel endpoint agent

This guide is for the IT lead deploying Sentinel to a collections floor. It covers what
Windows builds are supported and what changes on the older ones, how audio devices have
to be configured, what the agent sees on screen, and the endpoint-protection work that has to
start before anything else.

Read the section on EDR allowlisting first if you are planning a schedule. It is the
item most likely to move your dates.

**Where this stands, so you can plan honestly.** The package, the service and the agent are
installed and record calls on Windows Server 2022 and 2025 in automated tests, with virtual
audio devices. They have not been tried on Windows 10 or 11, with a real headset, or with
your dialer, and no signed build exists. [solution-readiness.md](solution-readiness.md) has
the details and the known limits. Try one PC before you commit to dates.

## Windows support matrix

| Tier | Operating system | How audio is captured | What you get |
|---|---|---|---|
| A | Windows 11 (build 22000 or later), Windows Server 2022 or later | Process loopback | Full support |
| B | Windows 10 1903 (18362) through 22H2 (19045) | Endpoint loopback from a pinned device | Degraded support — see below |
| C | Windows 8.1, Windows 10 earlier than 1903, 32-bit x86, ARM64 | Not possible | The installer blocks |

The dividing line is a specific Windows API. Process loopback —
`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, reached through
`ActivateAudioInterfaceAsync` — captures the audio of one named process and nothing
else. It requires Windows 11 or Server 2022. Windows 10 client builds top out at 19045
and do not have it, at any patch level.

If you have seen the threshold quoted as "build 20348 or later", that figure is the
Windows Server 2022 build number. It is not a Windows 10 build, and a Windows 10 machine
will never reach it. Treat every Windows 10 desktop on the floor as tier B.

The agent detects the tier at install time and again on every service start, because an
in-place feature update changes the answer. It reports `capture_tier` and `os_build` in
every heartbeat, and the portal's fleet view shows the tier distribution across your
estate so you can see what a Windows 11 upgrade would buy you.

## What tier B means for you

On tier A, Sentinel records the softphone and only the softphone. On tier B, that API
does not exist, so the agent records the audio stream going to one audio device instead.

That means: on a tier B machine, whatever is being played to the agent's headset is
captured. Music, a Teams call, a YouTube video in another window, Windows notification
sounds. Not what is played through the laptop speakers, and not what other applications
send to other devices — but everything that reaches the pinned headset.

Someone in your organisation will ask whether Sentinel records agents' music. On tier B
the honest answer is that the audio stream does reach the agent, and there are two
mitigations. Use both:

**Device pinning.** If the policy pins no device, the agent records the headset the calling
application itself is using. With a device pinned, the agent captures only from a specific audio endpoint, identified by
its container ID, that an administrator has pinned in tenant policy. It never captures
from the system default device. If the pinned headset is not present, capture does not
start at all — the widget says "headset not detected" and the state is reported in the
heartbeat rather than silently falling back to something else.

**Foreign-audio suppression.** The agent watches whether the calling application is playing
anything, alongside the audio itself. When there is audio energy above the voice-detection
threshold but neither the application nor a program related to it (started by the same
program) has an active playback session, that audio is not call audio, even if the
application holds the microphone, as browser dialers do between calls. Those segments are
marked `foreign` in the frame header. The server stores them so that a reviewer can be
shown exactly what was set aside, and never sends them to speech recognition. They do not
start a recording and are not taken for the borrower speaking.

Windows reports a playback session slightly after the sound, so the second before the
application was seen to play and the 1.5 seconds after it was seen to stop count as the
call. If Windows cannot say for a moment what is playing, its last answer stands. Otherwise
doubt goes against the audio: an unrelated program that plays is marked foreign even when it
started after the call did. A dialer whose sound is played by a program it has no visible
relation to would therefore be recorded with the agent's side only, and the borrower's side
stored but not transcribed. The heartbeat reports `foreign_audio_suppressed`; if a floor
reports it during calls, look for that.

Suppression cannot separate two sounds. While the application is playing, everything on that
headset is recorded as the call. **That includes a browser page that keeps playing silence
between calls**, which Chrome and Edge do with echo cancellation on until the page releases
the microphone ([solution-readiness.md](solution-readiness.md), known limit 1). On such a
floor, music between calls on a tier B machine can still be recorded; pin the headset and
keep music off it, or use tier A.

The widget displays the capture tier, and tier B shows a distinct indicator, so the
agent can see which mode their machine is in.

## Pinning a headset by container ID

Device pinning is tenant configuration, delivered to the agent by `GET /v1/policy`. You
provide the container ID of the headset model your floor uses. The friendly name can be
supplied as a fallback, but the container ID is what the match is made on.

Use the container ID, not the endpoint ID. The endpoint ID changes when a headset is
unplugged and plugged into a different USB port; the container ID does not. Agents
unplug headsets constantly — during breaks, at shift change, when the cable snags — and
a device identity that changes on replug means capture silently stops for the rest of
the shift.

Practically this means you need to know which headset models are in use before you
deploy, and you need one policy entry per model. Mixed estates are normal; the policy
takes a list. This is one of the items on the Phase 0 checklist for exactly this reason.

## What the agent sees

A small window, always on top, that says one of: not signed in, signing in, ready,
**RECORDING** in red, ready but offline, or not recording and why. It has buttons to sign
in, sign out and open the portal. If signing in cannot work, because the PC has not been
set up or the service is not running, there is no button and it says what to do. It can be dragged anywhere and stays where it was put,
for each Windows user separately.

It has no close button and cannot be minimised, because it is the recording indicator. It
does not take the keyboard away from the dialer. Ctrl+Alt+Shift+M moves the keyboard to it
and Esc moves it back.

If Windows does not let the agent use the microphone, it says so before any call, with a
button that opens the setting, and is ready again within seconds of the change
([below](#allow-the-microphone)).

If a call was not recorded for any other reason, the window says so and why until the next
one is recorded, and does not go back to "ready".

If nobody uses the keyboard or mouse for 30 minutes and there is no call, the agent signs
out, so that the next person at that PC is not recorded as the last. **Calls are not
recorded until somebody signs in again**, and the window says so. The limit is
`idle_signout_minutes` in the tenant's policy; 0 turns it off.

Confirming a call afterwards, and an agent's own figures, are in the portal, behind the
Open portal button. An earlier design showed them in the widget itself, as a web page in
WebView2. That page's source is still in `web/widget` and is no longer packaged, so there
is no WebView2 runtime to install and nothing for the installer to download.

## Installing

`client/installer/README.md` has the command line, every setting, and how to change one
later. The service starts with Windows, without the usual two-minute delay of a "delayed
start" service, because calls made during those two minutes would not be recorded.

## Allow the microphone

Windows can forbid desktop applications to use the microphone. On Windows Server 2025 it does
so by default for each new user; on Windows 10 and 11 it normally does not. The agent then
cannot record, and says so in its window. It never changes the setting itself, so set it
before the rollout.

Allow it for everybody with the group policy *Computer Configuration > Administrative
Templates > Windows Components > App Privacy > Let Windows apps access the microphone*, set
to *Force Allow*, or for one person under *Settings > Privacy & security > Microphone*, where
both *Microphone access* and *Let desktop apps access your microphone* must be on. The policy
covers desktop applications although its name does not say so, and it overrules what the
person has set.

## Check your dialer

Run `sentinel-probe.exe` on a floor PC during a few real calls. It prints when it sees a call
start and end, sends nothing, and keeps no audio unless told to. Two things to look for:

- **Does the dialer keep the microphone between calls?** In a browser, the tab's recording
  dot then stays on. Calls less than ten seconds apart end up in one recording. Ask the
  vendor whether it can release the microphone after each call.
- **Does muting release the microphone?** The recording then ends after three seconds.

## What is not supported

**A web proxy.** The agent connects to the gateway directly, on port 443, and does not read
Windows' proxy settings. Its upload is a WebSocket with a client certificate, which a proxy
that inspects traffic breaks in any case. If desktops reach the internet only through a
proxy, allow the gateway's host name directly.

**Reading the account number from the dialer.** Recordings carry the user, the PC and the
time, not the loan account. The policy has a field for it (`uia_account_ref_selector`), and
the agent ignores it. Matching a call to an account is done on the server, from the
dialer's call records.

## Windows 10 end of support

Windows 10 reached end of support in October 2025. Any tier B fleet is running on
Extended Security Updates.

This has three consequences worth putting in front of whoever signs off the deployment.
Your ESU coverage has an end date, and it is worth knowing whether it falls before or
after your Sentinel contract term. Your bank client's security reviewer will ask about it
independently of Sentinel, and the answer is easier if you have already documented it.
And the capture quality difference between tier A and tier B is real, so a Windows 11
upgrade programme that you were already considering has an additional argument behind it.

Sentinel supports tier B properly and will keep doing so. This is a note about your
estate, not a threat to withdraw support.

## The endpoint protection conversation

Start this in Phase 0. Not Phase 2, not when the pilot machines are being imaged. Phase
0.

Here is what the Sentinel agent does, described the way a detection engine sees it. It
runs a background process that captures audio from the microphone and from the system's
audio output. It maintains an outbound network connection and continuously uploads that
audio to a remote server. It runs a window that is not in the taskbar. It is launched by
a SYSTEM service that restarts it if it exits. It writes an encrypted local database
that the user cannot read.

That is, feature for feature, the behavioural signature of a keylogger with audio
capture. Any competent endpoint protection product will flag it, and the better the
product, the more confidently it will flag it. This is not a sign that something is
wrong with the agent; it is the correct output of a detection engine looking at those
behaviours. Code signing with an EV certificate helps with reputation-based heuristics
and does not, on its own, prevent a behavioural detection.

What this means for your plan:

**It takes calendar time, not engineering time.** Getting an allowlist entry through a
security vendor is a ticket, a review, and often a conversation with a named engineer.
Two to six weeks is normal. None of that time is compressible by working harder on the
software.

**You need to know your vendor and your policy owner before you start.** Which product,
which console, who administers it, and who is allowed to approve an exclusion. If the
console is managed by your bank client rather than by you, that is a longer conversation
and it needs to start earlier.

**Ask for a behavioural exclusion scoped to the signed binaries**, by publisher and path,
rather than a blanket folder exclusion. A blanket exclusion is easier to get and worse
for everyone, and your bank's security reviewer may well object to it later.

**Test on a machine with the production policy applied**, not a machine with protection
relaxed for testing. A pilot that passes on an unprotected image tells you nothing.

The Phase 2 acceptance gate includes zero EDR quarantines across five full shifts on ten
machines. That gate is not passable if the allowlisting conversation starts when the
pilot does.
