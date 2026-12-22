//! A stand-in calling application for tests. Holds the microphone, plays the borrower's
//! voice, and does both when the script says.
//!
//! It never plays the agent's voice: that has to come from another process, or process
//! loopback on this one would record both sides. `call-rig call` runs the pair.

fn main() -> anyhow::Result<()> {
    imp::main()
}

#[cfg(not(windows))]
mod imp {
    pub fn main() -> anyhow::Result<()> {
        anyhow::bail!("fake-call needs Windows")
    }
}

#[cfg(windows)]
mod imp {
    use sentinel_capture::device::Direction;
    use sentinel_probe::clock::{mono_ms, sleep_until};
    use sentinel_probe::script::{Script, USAGE};
    use sentinel_probe::voice::{Speaker, Voice};
    use sentinel_probe::win::audio::{play_spans, Recorder};
    use sentinel_probe::win::endpoints::find;
    use serde_json::json;

    fn say(event: &str, script_ms: u64, extra: serde_json::Value) {
        println!(
            "{}",
            json!({ "event": event, "mono_ms": mono_ms(), "script_ms": script_ms, "detail": extra })
        );
    }

    pub fn main() -> anyhow::Result<()> {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        let script = Script::take(&mut args)?;
        let (mut mic, mut speaker, mut start_at) = (None, None, None);
        let (mut use_mic, mut use_speaker) = (true, true);
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            let mut value = || it.next().ok_or_else(|| anyhow::anyhow!("{a} needs a value"));
            match a.as_str() {
                "--mic" => mic = Some(value()?),
                "--speaker" => speaker = Some(value()?),
                "--no-mic" => use_mic = false,
                "--no-speaker" => use_speaker = false,
                "--start-at" => start_at = Some(value()?.parse::<f64>()?),
                _ => anyhow::bail!(
                    "usage: fake-call [--mic NAME] [--speaker NAME] [--no-mic] [--no-speaker] STEPS\n{USAGE}"
                ),
            }
        }
        anyhow::ensure!(!script.is_empty(), "nothing to do\n{USAGE}");
        let start_at = start_at.unwrap_or_else(|| mono_ms() + 200.0);
        let _com = sentinel_capture::windows::ComGuard::new()?;

        // The microphone on its own thread, as in most calling applications.
        let mic_spans = if use_mic { script.mic() } else { Vec::new() };
        let mic_thread = std::thread::spawn(move || -> anyhow::Result<()> {
            let _com = sentinel_capture::windows::ComGuard::new()?;
            for (from, to) in mic_spans {
                sleep_until(start_at + from as f64);
                let device = find(Direction::Capture, mic.as_deref())?;
                let mut rec = Recorder::open(&device, false)?;
                say("mic_open", from, json!(device.friendly_name));
                while mono_ms() < start_at + to as f64 {
                    rec.pump()?;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                drop(rec);
                say("mic_closed", to, json!(null));
            }
            Ok(())
        });

        let voice = Voice::new(Speaker::Far);
        for (from, to) in if use_speaker { script.speaker() } else { Vec::new() } {
            sleep_until(start_at + from as f64);
            let device = find(Direction::Render, speaker.as_deref())?;
            say("speaker_open", from, json!(device.friendly_name));
            let zero = play_spans(&device, &voice, &script.far(), from, to, start_at)?;
            say("speaker_closed", to, json!({ "script_zero_mono_ms": zero }));
        }
        mic_thread.join().expect("microphone thread")?;
        sleep_until(start_at + script.duration_ms() as f64);
        Ok(())
    }
}
