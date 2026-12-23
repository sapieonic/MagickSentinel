//! Runs the probe against a scripted call and checks what it reported.
//!
//! The checks are plain functions over the probe's event log and recordings, so they are
//! themselves tested off Windows; only the running needs Windows.

use crate::analyze::{content, read_call_wav, script_offset_ms};
use crate::script::Script;
use crate::voice::{Speaker, Voice};
use serde_json::Value;
use std::path::Path;

/// What makes the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum App {
    /// `fake-call`, with a microphone and a speaker unless told otherwise.
    Desktop { mic: bool, speaker: bool },
    /// `fake-call` with the microphone and silent, and a second one that plays, started from
    /// elsewhere: a dialer between calls, and music.
    Beside,
    /// A real browser running `client/e2e/call.html`.
    Browser(Dialler),
}

/// What a web page does with its sound between two calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialler {
    /// Closes the connection and detaches the audio element from it.
    Tidy,
    /// Closes the connection, and leaves its stream on the audio element.
    Plain,
    /// Has an audio context open all along, for ringing tones, say.
    WithContext,
    /// Tidy, and the other party mutes their microphone whenever they are not speaking.
    FarMutes,
    /// Tidy, with the browser's echo cancellation and other processing off.
    RawMicrophone,
}

impl App {
    pub fn is_browser(self) -> bool {
        matches!(self, App::Browser(_))
    }
}

/// One expected recording: how it ends, and whether it carries on from the one before.
pub type Expected = (&'static str, bool);

pub struct Scenario {
    pub name: &'static str,
    pub app: App,
    pub script: &'static str,
    pub calls: &'static [Expected],
    /// Not part of `all`: it asks for more than can be promised, and shows what happens.
    pub extra: bool,
}

const BOTH: App = App::Desktop { mic: true, speaker: true };

/// Every scenario, in the order they run.
pub const ALL: &[Scenario] = &[
    Scenario { name: "hangup", app: BOTH, script: "--talk 8 --hangup", calls: &[("hangup", false)], extra: false },
    Scenario {
        name: "silence-then-more",
        app: BOTH,
        script: "--talk 6 --quiet 13 --talk 5 --hangup",
        calls: &[("silence", false), ("hangup", true)],
        extra: false,
    },
    // The rule is about the microphone: the borrower talking on does not keep it open.
    Scenario {
        name: "borrower-monologue",
        app: BOTH,
        script: "--talk 6 --far 13 --talk 5 --hangup",
        calls: &[("silence", false), ("hangup", true)],
        extra: false,
    },
    Scenario {
        name: "second-call",
        app: BOTH,
        script: "--talk 5 --hangup --idle 7 --talk 5 --hangup",
        calls: &[("hangup", false), ("hangup", false)],
        extra: false,
    },
    // The microphone goes away for less than the wrap time: one call, not two.
    Scenario {
        name: "hold",
        app: BOTH,
        script: "--talk 5 --hold 1.5 --talk 5 --hangup",
        calls: &[("hangup", false)],
        extra: false,
    },
    // The next borrower is dialled while the application still holds the microphone, before
    // the silence rule would have ended the record by itself. The borrower answers first: an
    // agent who speaks in the quarter of a second before the new sound is noticed is taken
    // to be going on with the call before.
    Scenario {
        name: "next-call-same-microphone",
        app: BOTH,
        script: "--talk 6 --pause 6 --far 2 --talk 5 --hangup",
        calls: &[("hangup", false), ("hangup", false)],
        extra: false,
    },
    Scenario {
        name: "the-next-desk-is-no-reason-to-go-on",
        app: BOTH,
        script: "--talk 8 --murmur 14 --talk 5 --hangup",
        calls: &[("silence", false), ("hangup", true)],
        extra: false,
    },
    Scenario {
        name: "dictation-is-not-a-call",
        app: App::Desktop { mic: true, speaker: false },
        script: "--near 8 --hangup",
        calls: &[],
        extra: false,
    },
    Scenario {
        name: "video-is-not-a-call",
        app: App::Desktop { mic: false, speaker: true },
        script: "--far 8 --hangup",
        calls: &[],
        extra: false,
    },
    // On tier B the player is recorded like anything else on that speaker.
    Scenario {
        name: "another-application-is-not-the-call",
        app: App::Beside,
        script: "--pause 3 --far 10 --pause 2 --hangup",
        calls: &[],
        extra: false,
    },
    Scenario {
        name: "browser-hangup",
        app: App::Browser(Dialler::Tidy),
        script: "--talk 8 --hangup --idle 7 --talk 5 --hangup",
        calls: &[("hangup", false), ("hangup", false)],
        extra: false,
    },
    Scenario {
        name: "browser-silence",
        app: App::Browser(Dialler::Tidy),
        script: "--talk 6 --far 13 --talk 5 --hangup",
        calls: &[("silence", false), ("hangup", true)],
        extra: false,
    },
    // Not promised: with echo cancellation, which is on unless a page turns it off, Chrome and
    // Edge go on playing from the first call until the page lets go of the microphone,
    // whatever it does with its connections. "raw-microphone" has it off.
    Scenario {
        name: "browser-next-call-same-microphone",
        app: App::Browser(Dialler::Tidy),
        script: "--pause 3 --talk 6 --pause 6 --far 2 --talk 5 --hangup",
        calls: &[("hangup", false), ("hangup", false)],
        extra: true,
    },
    Scenario {
        name: "browser-next-call-element-kept",
        app: App::Browser(Dialler::Plain),
        script: "--talk 6 --pause 6 --far 2 --talk 5 --hangup",
        calls: &[("hangup", false), ("hangup", false)],
        extra: true,
    },
    Scenario {
        name: "browser-next-call-with-audio-context",
        app: App::Browser(Dialler::WithContext),
        script: "--talk 6 --pause 6 --far 2 --talk 5 --hangup",
        calls: &[("hangup", false), ("hangup", false)],
        extra: true,
    },
    Scenario {
        name: "browser-next-call-raw-microphone",
        app: App::Browser(Dialler::RawMicrophone),
        script: "--pause 3 --talk 6 --pause 6 --far 2 --talk 5 --hangup",
        calls: &[("hangup", false), ("hangup", false)],
        extra: true,
    },
    // For comparison with the pauses above: the same call, its far side quiet or muted.
    Scenario {
        name: "browser-far-side-quiet",
        app: App::Browser(Dialler::Tidy),
        script: "--talk 6 --quiet 6 --far 2 --talk 5 --hangup",
        calls: &[("hangup", false)],
        extra: true,
    },
    Scenario {
        name: "browser-far-side-muted",
        app: App::Browser(Dialler::FarMutes),
        script: "--talk 6 --quiet 6 --far 2 --talk 5 --hangup",
        calls: &[("hangup", false)],
        extra: true,
    },
];

impl Scenario {
    pub fn script(&self) -> Script {
        Script::take(&mut self.script.split(' ').map(String::from).collect())
            .expect("built-in script")
    }
}

/// How long sound takes from a player to a recorder on this machine's virtual devices.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct Calibration {
    /// Played on the speaker, heard in its loopback.
    pub loopback_ms: f64,
    /// Played into the cable, heard on the microphone.
    pub cable_ms: f64,
}

/// What the rig itself did, on the shared clock.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Truth {
    /// When the application opened and closed the microphone, in pairs.
    pub mic: Vec<(f64, f64)>,
    /// When it started and stopped playing.
    #[serde(default)]
    pub speaker: Vec<(f64, f64)>,
    /// When script time zero was played to the speaker. Unknown for a browser, whose
    /// jitter buffer adds a delay nobody reports.
    pub far_zero: Option<f64>,
    /// When script time zero was played into the cable.
    pub near_zero: f64,
    pub calibration: Calibration,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Check {
    pub ok: bool,
    pub what: String,
}

const DETECT_WITHIN_MS: f64 = 1_000.0;
/// Ten seconds, less 100 ms for a last syllable that fades out below the VAD's threshold.
const SILENCE_MS: std::ops::RangeInclusive<f64> = 9_900.0..=11_500.0;
/// How long an application must not have played for its next sound to be another call.
const PLAYBACK_GAP_MS: f64 = 3_000.0;
const HANGUP_WITHIN_MS: f64 = 4_000.0;
const MAX_SKEW_MS: f64 = 100.0;

/// Judge a run from the probe's events. Recordings are found through the events.
pub fn judge(s: &Scenario, events: &[Value], truth: &Truth) -> Vec<Check> {
    let mut out = Vec::new();
    let mut check = |ok: bool, what: String| out.push(Check { ok, what });
    let named =
        |name: &str| events.iter().filter(|e| e["event"] == name).collect::<Vec<&Value>>();
    let at = |e: &Value| e["mono_ms"].as_f64().unwrap_or(f64::NAN);

    let errors = named("error");
    check(errors.is_empty(), format!("no errors reported; got {errors:?}"));

    if s.calls.is_empty() {
        let started = named("call_started").len();
        check(started == 0, format!("no call recorded; got {started}"));
        if s.app == App::Beside && named("listening").iter().any(|e| e["tier"] == "B") {
            let heard = |e: &&Value| e["far"]["voiced_s"].as_f64();
            let heard: f64 = named("level").iter().filter_map(heard).sum();
            check(heard >= 5.0, format!("the other application was heard for {heard:.1} s"));
        }
        return out;
    }

    for (i, (opened, _)) in truth.mic.iter().enumerate() {
        // A pause too short to disarm produces no second detection, by design.
        if i > 0 && opened - truth.mic[i - 1].1 < 3_000.0 {
            continue;
        }
        for name in ["app_detected", "listening"] {
            let seen = named(name).into_iter().map(at).find(|t| t >= opened);
            let took = seen.map_or(f64::INFINITY, |t| t - opened);
            check(
                took <= DETECT_WITHIN_MS,
                format!("{name} {took:.0} ms after the microphone opened (limit {DETECT_WITHIN_MS})"),
            );
        }
    }

    let (started, ended) = (named("call_started"), named("call_ended"));
    let got: Vec<(String, bool)> = started
        .iter()
        .zip(&ended)
        .map(|(s, e)| (e["reason"].as_str().unwrap_or("?").to_string(), !s["continues"].is_null()))
        .collect();
    let same = started.len() == s.calls.len()
        && ended.len() == s.calls.len()
        && got.iter().zip(s.calls).all(|(g, w)| g.0 == w.0 && g.1 == w.1);
    check(same, format!("calls as (reason, continued) {got:?}, expected {:?}", s.calls));

    let script = s.script();
    let near_voice = Voice::new(Speaker::Near);
    for (call, e) in ended.iter().enumerate() {
        let n = call + 1;
        let ended_at = at(e);
        match e["reason"].as_str() {
            Some("silence") => {
                let heard_zero = truth.near_zero + truth.calibration.cable_ms;
                let last_word = script
                    .near()
                    .iter()
                    .map(|&(_, end)| heard_zero + near_voice.last_sound_before(end as f64))
                    .filter(|t| *t < ended_at)
                    .fold(f64::NAN, f64::max);
                let took = ended_at - last_word;
                check(
                    SILENCE_MS.contains(&took),
                    format!("call {n} ended {took:.0} ms after the microphone went quiet ({SILENCE_MS:?})"),
                );
            }
            Some("hangup") => {
                // Either it let go of the microphone, or it went on to the next call.
                let closed = truth.mic.iter().map(|m| m.1);
                let next = truth.speaker.windows(2).map(|w| (w[0].1, w[1].0));
                let next = next.filter(|(end, start)| start - end >= PLAYBACK_GAP_MS).map(|g| g.1);
                // A page's word that it is playing takes a moment to arrive.
                let over =
                    closed.chain(next).filter(|t| *t < ended_at + 200.0).fold(f64::NAN, f64::max);
                let took = ended_at - over;
                check(
                    took <= HANGUP_WITHIN_MS,
                    format!("call {n} ended {took:.0} ms after hangup (limit {HANGUP_WITHIN_MS})"),
                );
            }
            _ => {}
        }

        let Some(path) = e["wav"].as_str() else {
            check(false, format!("call {n} has no recording"));
            continue;
        };
        let (far, near) = match read_call_wav(Path::new(path)) {
            Ok(v) => v,
            Err(err) => {
                check(false, format!("call {n}: {err}"));
                continue;
            }
        };
        judge_audio(&format!("call {n}"), &script, truth, &far, &near, &mut check);
    }
    out
}

/// Whether each channel holds its own speaker and nobody else, at the same point of the
/// script.
pub fn judge_audio(
    call: &str,
    script: &Script,
    truth: &Truth,
    far: &[i16],
    near: &[i16],
    check: &mut impl FnMut(bool, String),
) {
    let (cf, cn) = (content(far), content(near));
    check(cf.is_only(Speaker::Far), format!("{call} far channel has only the borrower: {cf:?}"));
    check(cn.is_only(Speaker::Near), format!("{call} near channel has only the agent: {cn:?}"));

    let Some(far_zero) = truth.far_zero else { return };
    let (far_at, far_sure) = script_offset_ms(far, &Voice::new(Speaker::Far), &script.far());
    let (near_at, near_sure) = script_offset_ms(near, &Voice::new(Speaker::Near), &script.near());
    let c = truth.calibration;
    let skew = (near_at - far_at) - ((truth.near_zero + c.cable_ms) - (far_zero + c.loopback_ms));
    check(
        skew.abs() <= MAX_SKEW_MS && far_sure > 0.5 && near_sure > 0.5,
        format!(
            "{call} channels aligned to {skew:.0} ms (limit {MAX_SKEW_MS}, match {far_sure:.2}/{near_sure:.2})"
        ),
    );
}

#[cfg(windows)]
pub use run::{place_call, prove, run};

#[cfg(windows)]
mod run {
    use super::*;
    use crate::clock::{mono_ms, sleep_until};
    use crate::win::audio::{play, play_spans, Recorder, RECORD_RATE};
    use crate::win::endpoints::find;
    use anyhow::{anyhow, bail, ensure, Context, Result};
    use sentinel_capture::device::{AudioDevice, Direction};
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    /// Where the agent's voice goes in, to come out of the default microphone.
    const CABLE_IN: &str = "Speakers (VB-Audio";

    /// Kills what it holds, so a failed run leaves nothing behind.
    struct Running(Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &self.0.id().to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = self.0.wait();
        }
    }

    fn beside_me(exe: &str) -> Result<PathBuf> {
        Ok(std::env::current_exe()?.with_file_name(exe))
    }

    /// The agent's voice, going into the cable.
    ///
    /// It plays from before the call until after it, silent outside the script. Call
    /// detection takes a program that starts playing just after a microphone is opened
    /// for the other half of that call, and this one must not look like that.
    struct Mouth {
        start_at: Arc<OnceLock<f64>>,
        done: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<Result<Option<f64>>>,
    }

    impl Mouth {
        fn open(script: &Script) -> Mouth {
            let (start_at, done) = (Arc::new(OnceLock::new()), Arc::new(AtomicBool::new(false)));
            let (when, stop, script) = (start_at.clone(), done.clone(), script.clone());
            let thread = std::thread::spawn(move || {
                let cable = find(Direction::Render, Some(CABLE_IN))?;
                let level = |ms| script.mic_level(ms);
                play(&cable, &Voice::new(Speaker::Near), level, &when, || stop.load(Relaxed))
            });
            Mouth { start_at, done, thread }
        }

        fn begin(&self, start_at: f64) {
            let _ = self.start_at.set(start_at);
        }

        /// Stop, returning when the script's zero was really played.
        fn close(self) -> Result<f64> {
            self.done.store(true, Relaxed);
            self.thread.join().expect("mouth")?.context("the cable played nothing")
        }
    }

    /// Start a program from a shell, as a person would. Started directly it would be this
    /// program's child, and call detection would count what `Mouth` plays as its own.
    fn launch(exe: &Path, args: &[String]) -> Command {
        use std::os::windows::process::CommandExt;
        let quoted: Vec<String> = args.iter().map(|a| format!("\"{a}\"")).collect();
        let mut cmd = Command::new("cmd.exe");
        cmd.raw_arg(format!("/s /c \"\"{}\" {}\"", exe.display(), quoted.join(" ")));
        cmd
    }

    /// Check that the virtual devices do what the scenarios rely on, and measure their
    /// delays. Keeps the recordings in `out`.
    pub fn prove(out: &Path) -> Result<Calibration> {
        std::fs::create_dir_all(out)?;
        let speaker = find(Direction::Render, None)?;
        let mic = find(Direction::Capture, None)?;
        println!("speaker: {}\nmicrophone: {}", speaker.friendly_name, mic.friendly_name);
        ensure!(
            !speaker.friendly_name.contains(CABLE_IN),
            "the default speaker feeds the microphone; far and near could not be told apart"
        );
        let script = Script::take(&mut vec!["--talk".into(), "6".into()])?;
        let start_at = mono_ms() + 500.0;
        let mouth = Mouth::open(&script);
        mouth.begin(start_at);

        let record = |device: AudioDevice| {
            std::thread::spawn(move || -> Result<(Vec<i16>, f64)> {
                let mut rec = Recorder::open(&device, true)?;
                while mono_ms() < start_at + 7_500.0 {
                    rec.pump()?;
                    std::thread::sleep(Duration::from_millis(10));
                }
                let at = rec
                    .first_at_ms
                    .ok_or_else(|| anyhow!("{} delivered no audio at all", device.friendly_name))?;
                Ok((std::mem::take(&mut rec.samples), at))
            })
        };
        let (loopback, microphone) = (record(speaker.clone()), record(mic));

        sleep_until(start_at);
        let far_voice = Voice::new(Speaker::Far);
        let far_zero = play_spans(&speaker, &far_voice, &script.far(), 7_000, start_at)?;
        let near_zero = mouth.close()?;

        let mut delays = Vec::new();
        for (name, rec, who, zero) in [
            ("loopback", loopback, Speaker::Far, far_zero),
            ("microphone", microphone, Speaker::Near, near_zero),
        ] {
            let (samples, first_at) = rec.join().expect("recorder")?;
            crate::analyze::write_wav(&out.join(format!("prove-{name}.wav")), RECORD_RATE, &samples)?;
            let c = content(&samples);
            let (at, sure) = script_offset_ms(&samples, &Voice::new(who), &script.far());
            let delay = first_at + at - zero;
            println!("{name}: {c:?}, delay {delay:.0} ms, match {sure:.2}");
            ensure!(c.is_only(who), "{name} should carry only the {who:?} voice");
            ensure!(sure > 0.6, "{name} does not carry what was played");
            delays.push(delay);
        }
        Ok(Calibration { loopback_ms: delays[0], cable_ms: delays[1] })
    }

    /// Run one scenario. Leaves the probe's log and recordings in `out/<name>`.
    pub fn run(
        s: &Scenario,
        probe: &Path,
        browser: Option<&Path>,
        tier: Option<&str>,
        calibration: Calibration,
        out: &Path,
    ) -> Result<Vec<Check>> {
        let dir = out.join(s.name);
        std::fs::create_dir_all(&dir)?;
        let script = s.script();

        let mut cmd = Command::new(probe);
        cmd.args(["--json", "--save-wav"]).arg(&dir);
        if let Some(t) = tier {
            cmd.args(["--tier", t]);
        }
        let mut child = Running(
            cmd.stdout(Stdio::piped())
                .stderr(std::fs::File::create(dir.join("probe-stderr.txt"))?)
                .spawn()
                .with_context(|| probe.display().to_string())?,
        );
        let stdout = child.0.stdout.take().context("probe stdout")?;
        let log_path = dir.join("events.jsonl");
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let reader = std::thread::spawn(move || -> Result<()> {
            let mut log = std::fs::File::create(log_path)?;
            for line in BufReader::new(stdout).lines() {
                let line = line?;
                writeln!(log, "{line}")?;
                let _ = tx.send(serde_json::from_str(&line)?);
            }
            Ok(())
        });
        let mut events = vec![rx
            .recv_timeout(Duration::from_secs(20))
            .context("the probe did not start; see probe-stderr.txt")?];
        let mouth = Mouth::open(&script);
        // Let it settle on an idle machine first: starting mid-call is another test.
        std::thread::sleep(Duration::from_millis(1_000));

        let mut truth = Truth { calibration, ..Truth::default() };
        match s.app {
            App::Desktop { mic, speaker } => {
                desktop(&script, &mouth, mic, speaker, false, &dir, &mut truth)?;
            }
            App::Beside => desktop(&script, &mouth, true, false, true, &dir, &mut truth)?,
            App::Browser(dialler) => {
                let browser = browser.context("this scenario needs --browser")?;
                in_browser(&script, dialler, &mouth, browser, &dir, &mut truth)?;
            }
        }
        // Long enough for a hangup to be noticed, or for a wrong extra call to show up.
        std::thread::sleep(Duration::from_millis(5_000));
        truth.near_zero = mouth.close()?;
        drop(child);
        reader.join().expect("reader")?;
        events.extend(rx.try_iter());

        if s.app.is_browser() {
            for path in events.iter().filter_map(|e| e["wav"].as_str()) {
                let (far, _) = read_call_wav(Path::new(path))?;
                println!(
                    "  far channel: longest stretch of exact zeros {} ms, of at most 3 {} ms",
                    crate::analyze::longest_below(&far, 0) / 16,
                    crate::analyze::longest_below(&far, 3) / 16,
                );
            }
        }
        let checks = judge(s, &events, &truth);
        let summary = json!({
            "scenario": s.name,
            "script": s.script,
            "mic": truth.mic,
            "far_zero": truth.far_zero,
            "near_zero": truth.near_zero,
            "checks": checks,
        });
        std::fs::write(dir.join("result.json"), serde_json::to_string_pretty(&summary)?)?;
        Ok(checks)
    }

    /// One scripted desktop call with both sides of it, and nothing listening.
    pub fn place_call(script: &Script, calibration: Calibration, dir: &Path) -> Result<Truth> {
        std::fs::create_dir_all(dir)?;
        let mut truth = Truth { calibration, ..Truth::default() };
        let mouth = Mouth::open(script);
        desktop(script, &mouth, true, true, false, dir, &mut truth)?;
        truth.near_zero = mouth.close()?;
        Ok(truth)
    }

    fn desktop(
        script: &Script,
        mouth: &Mouth,
        mic: bool,
        speaker: bool,
        beside: bool,
        dir: &Path,
        truth: &mut Truth,
    ) -> Result<()> {
        let start_at = mono_ms() + 1_000.0;
        mouth.begin(start_at);
        let mut args = script.to_args();
        args.extend(["--start-at".into(), start_at.to_string()]);
        let fake_call = beside_me("fake-call.exe")?;
        let player = beside.then(|| {
            let args = [&args[..], &["--no-mic".into()]].concat();
            launch(&fake_call, &args).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
        });
        let _player = player.transpose().context("the other fake-call")?.map(Running);
        if !mic {
            args.push("--no-mic".into());
        }
        if !speaker {
            args.push("--no-speaker".into());
        }
        let output = launch(&fake_call, &args).output().context("fake-call")?;
        std::fs::write(dir.join("fake-call.jsonl"), &output.stdout)?;
        ensure!(output.status.success(), "fake-call: {}", String::from_utf8_lossy(&output.stderr));
        let (mut opened, mut playing) = (0.0, 0.0);
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let e: Value = serde_json::from_str(line)?;
            let at = e["mono_ms"].as_f64().unwrap_or(0.0);
            match e["event"].as_str() {
                Some("mic_open") => opened = at,
                Some("mic_closed") => truth.mic.push((opened, at)),
                Some("speaker_open") => playing = at,
                Some("speaker_closed") => {
                    truth.speaker.push((playing, at));
                    truth.far_zero = e["detail"]["script_zero_mono_ms"].as_f64();
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Notes when any of an application's playback sessions is active, 20 times a second.
    struct PlaybackWatch {
        done: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<Result<Vec<(f64, bool)>>>,
    }

    impl PlaybackWatch {
        fn start(exe: String) -> PlaybackWatch {
            let done = Arc::new(AtomicBool::new(false));
            let stop = done.clone();
            let thread = std::thread::spawn(move || {
                sentinel_capture::windows::ensure_com()?;
                let mut seen: Vec<(f64, bool)> = Vec::new();
                while !stop.load(Relaxed) {
                    let at = mono_ms();
                    let playing = crate::win::sessions::list()?.iter().any(|s| {
                        s.direction == Direction::Render
                            && s.state == "active"
                            && s.process.eq_ignore_ascii_case(&exe)
                    });
                    seen.push((at, playing));
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(seen)
            });
            PlaybackWatch { done, thread }
        }

        fn stop(self) -> Result<Vec<(f64, bool)>> {
            // The last connection was closed only just now.
            std::thread::sleep(Duration::from_millis(2_000));
            self.done.store(true, Relaxed);
            self.thread.join().expect("playback watch")
        }
    }

    fn in_browser(
        script: &Script,
        dialler: Dialler,
        mouth: &Mouth,
        browser: &Path,
        dir: &Path,
        truth: &mut Truth,
    ) -> Result<()> {
        let mut far = Voice::new(Speaker::Far).render(16_000, script.duration_ms());
        for (i, s) in far.iter_mut().enumerate() {
            let ms = i as u64 / 16;
            if !script.far().iter().any(|&(a, b)| ms >= a && ms < b) {
                *s = 0;
            }
        }
        let far_path = dir.join("far.wav");
        crate::analyze::write_wav(&far_path, 16_000, &far)?;
        let server = crate::httpd::serve(vec![
            (
                "/call.html".into(),
                "text/html; charset=utf-8",
                include_bytes!("../../e2e/call.html").to_vec(),
            ),
            ("/far.wav".into(), "audio/wav", std::fs::read(&far_path)?),
        ])?;
        let profile = std::env::temp_dir().join(format!("call-rig-{}", mono_ms() as u64));
        let url = format!(
            "http://127.0.0.1:{}/call.html?dialler={dialler:?}&mic={}&speaker={}&far={}",
            server.port,
            serde_json::to_string(&script.mic())?,
            serde_json::to_string(&script.speaker())?,
            serde_json::to_string(&script.far())?
        );
        let args = [
            &format!("--user-data-dir={}", profile.display()),
            "--no-first-run",
            "--no-default-browser-check",
            "--do-not-de-elevate",
            // Grants the microphone without a prompt. The microphone is real.
            "--use-fake-ui-for-media-stream",
            "--autoplay-policy=no-user-gesture-required",
            &url,
        ]
        .map(String::from);
        let name = browser.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let watch = PlaybackWatch::start(name);
        let _browser = Running(
            launch(browser, &args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| browser.display().to_string())?,
        );

        let mut log = std::fs::File::create(dir.join("browser.jsonl"))?;
        let deadline = mono_ms() + 60_000.0 + script.duration_ms() as f64;
        let (mut opened, mut playing) = (0.0, 0.0);
        loop {
            let left = (deadline - mono_ms()).max(0.0) as u64;
            let (at, body) = server
                .log
                .recv_timeout(Duration::from_millis(left))
                .context("the page went quiet")?;
            writeln!(log, "{at:.0} {body}")?;
            let e: Value = serde_json::from_str(&body)?;
            match e["event"].as_str() {
                Some("mic_open") => {
                    opened = at;
                    mouth.begin(at); // only the first counts
                }
                Some("mic_closed") => truth.mic.push((opened, at)),
                Some("playing") => playing = at,
                Some("stopped") => truth.speaker.push((playing, at)),
                Some("error") => bail!("the page failed: {body}"),
                Some("done") => break,
                _ => {}
            }
        }
        // What the rule about the next call depends on, and nobody documents.
        let seen = watch.stop()?;
        let since = truth.mic.first().map_or(0.0, |m| m.0);
        let marks = |spans: &[(f64, f64)]| {
            let span = |s: &(f64, f64)| format!("{:.0} to {:.0}", s.0 - since, s.1 - since);
            spans.iter().map(span).collect::<Vec<_>>().join(", ")
        };
        let mut sessions: Vec<(f64, f64)> = Vec::new();
        for pair in seen.windows(2).filter(|p| p[1].1) {
            match sessions.last_mut() {
                Some(last) if pair[0].1 => last.1 = pair[1].0,
                _ => sessions.push((pair[1].0, pair[1].0)),
            }
        }
        println!(
            "  ms after the microphone opened: microphone {}; connection {}; playback session {}",
            marks(&truth.mic),
            marks(&truth.speaker),
            marks(&sessions),
        );
        ensure!(
            truth.mic.len() == script.mic().len(),
            "the page reported {} of {} microphone uses",
            truth.mic.len(),
            script.mic().len()
        );
        Ok(())
    }
}
