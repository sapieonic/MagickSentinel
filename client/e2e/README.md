# Running the Windows client for real

`.github/workflows/windows-e2e.yml` runs this for every pull request and push to `main` that
changes the client, the gateway or the database schema, and by hand for any other branch
(Actions, "Windows end-to-end", "Run workflow"). It needs no audio hardware.

## The pieces

| | |
|---|---|
| `setup-audio.ps1` | installs two virtual audio devices on a throwaway Windows machine |
| `microphone-switches.ps1` | sets Windows' microphone switches every way and compares them with what the agent makes of them |
| `installer-test.ps1` | installs, reconfigures, upgrades and uninstalls the MSI |
| `system-test.ps1` | the MSI, the service, the agent, the real gateway and PostgreSQL, with calls through all of it |
| `widget-screenshots.ps1` | a picture of the widget in every state |
| `idp_tls.py` | `deploy/smoke/idp.py`, the stand-in for Google's sign-in, over HTTPS |
| `call.html` | a call in a web page: real microphone, remote voice over a peer connection |
| `sentinel-probe.exe` | runs the agent's call detection and capture, and prints what it sees |
| `fake-call.exe` | a calling application that follows a script |
| `call-rig.exe` | runs scenarios, plays the agent's voice into the microphone, checks the result |

The three programs are built by `cargo build -p sentinel-probe`. None of them is in the MSI.

## How far is told from near

The borrower's voice plays on **Speakers (Scream)**. The agent's voice is played into
**Speakers (VB-Audio Virtual Cable)**, which comes out of the microphone **CABLE Output**. `call-rig` plays the agent's voice
itself rather than letting `fake-call` do it: process loopback records everything the calling
application plays, so it would otherwise hear both.

The two voices have different pitches and irregular, fixed syllable patterns. A recording
therefore shows whose voice is on which channel, and when each word was heard. `call-rig prove`
checks the devices and measures their delays first, so that the delays are not blamed on the
client.

## Scripts

    call-rig call --out DIR --talk 8 --quiet 12 --talk 5 --hangup
    call-rig call --out DIR --talk 5 --far 12 --hold 1.5 --near 3 --hangup --idle 6 --talk 4 --hangup

`fake-call` alone takes the same steps; it is then a call whose agent never speaks.

## Scenarios

    call-rig scenario all    --probe sentinel-probe.exe --calibration out\prove\calibration.json --out out\desktop
    call-rig scenario hangup --tier B ...
    call-rig scenario all    --browser "C:\Program Files\Google\Chrome\Application\chrome.exe" ...

The list is `ALL` in `sentinel-probe/src/scenario.rs`, with the limits below it. Each leaves the
probe's events, the recordings and `result.json` in its own directory.

Scenarios marked `extra` are not part of `all`. They show what happens where the client cannot
do better, such as a web page that keeps the microphone from one call to the next.

## The whole product

`system-test.ps1` runs the agent as a local user without administrator rights, signs in by
pressing the widget's button, places calls, and compares what the gateway stored with what was
said. The user starts with the microphone switched off in Windows' privacy settings: the widget
has to say so before any call and tell the server, and be ready by itself once it is switched on.
The memory and CPU figures are in the summary of the workflow run. On a throwaway machine
with the virtual devices, PostgreSQL, Python and OpenSSL:

    $env:CI = 1
    client\e2e\system-test.ps1 -Msi Sentinel.msi -Tools DIR -Calibration out\prove\calibration.json -Out out\system

`DIR` holds `call-rig.exe`, `fake-call.exe` and `gateway.exe`.

## Trying detection on your own PC

Download the `sentinel-probe` artifact of a run and start it, then make a call.
Nothing is sent anywhere, and no audio is saved unless you add `--save-wav DIR`.
Do **not** run `setup-audio.ps1` on your own PC: it installs test drivers.
