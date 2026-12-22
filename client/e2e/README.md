# Running the Windows client for real

`.github/workflows/windows-e2e.yml` runs this on every push. It needs no audio hardware.

## The pieces

| | |
|---|---|
| `setup-audio.ps1` | installs two virtual audio devices on a throwaway Windows machine |
| `call.html` | a call in a web page: real microphone, remote voice over a peer connection |
| `sentinel-probe.exe` | runs the agent's call detection and capture, and prints what it sees |
| `fake-call.exe` | a calling application that follows a script |
| `call-rig.exe` | runs scenarios, plays the agent's voice into the microphone, checks the result |

The last three are built by `cargo build -p sentinel-probe`. None of them is in the MSI.

## How far is told from near

The borrower's voice plays on **Speakers (Scream)**. The agent's voice is played into **CABLE
Input**, which comes out of the microphone **CABLE Output**. `call-rig` plays the agent's voice
itself rather than letting `fake-call` do it: process loopback records everything the calling
application plays, so it would otherwise hear both.

The two voices have different pitches and irregular, fixed syllable patterns. A recording
therefore shows whose voice is on which channel, and when each word was heard. `call-rig prove`
checks the devices and measures their delays first, so that the delays are not blamed on the
client.

## Scripts

    call-rig call --talk 8 --quiet 12 --talk 5 --hangup
    call-rig call --talk 5 --far 12 --hold 1.5 --near 3 --hangup --idle 6 --talk 4 --hangup

`fake-call` alone takes the same steps; it is then a call whose agent never speaks.

## Scenarios

    call-rig scenario all    --probe sentinel-probe.exe --calibration out\prove\calibration.json --out out\desktop
    call-rig scenario hangup --tier B ...
    call-rig scenario all    --browser "C:\Program Files\Google\Chrome\Application\chrome.exe" ...

The list is `ALL` in `sentinel-probe/src/scenario.rs`, with the limits below it. Each leaves the
probe's events, the recordings and `result.json` in its own directory.

## Trying detection on your own PC

Download the `sentinel-probe` artifact of a run and start it, then make a call.
Nothing is sent anywhere, and no audio is saved unless you add `--save-wav DIR`.
Do **not** run `setup-audio.ps1` on your own PC: it installs test drivers.
