//! `sentinel-probe`: what call detection sees on this PC, as it happens.

use sentinel_capture::tier::{CaptureTier, TierDetection};
use sentinel_core::config::SoftphoneConfig;
use sentinel_probe::clock::mono_ms;
use sentinel_probe::engine::{Engine, Event, Options};
use sentinel_probe::platform::{self, ScriptedMonitor, ScriptedSource};
use sentinel_probe::script::Script;
use serde_json::json;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

const HELP: &str = "\
sentinel-probe: shows what Sentinel's call detection sees on this PC.

This is a diagnostic tool. It is not part of the installed product, it does not
sign in, and nothing it hears leaves this computer. It listens to the microphone
and speakers only while another application is using the microphone, and it saves
no audio unless you ask it to with --save-wav.

Start it, make a call in any application or browser, and watch. Ctrl+C to stop.

  --json            one JSON object per line instead of text
  --save-wav DIR    also save each call as DIR\\call-NNN.wav (left: the other
                    party, right: your microphone)
  --for SECONDS     stop by itself
  --tier A|B        how to capture the other party; default: best this PC supports
  --exclude NAME    never treat this program as a call (e.g. recorder.exe);
                    may be repeated
  --only NAME       treat only this program as a call; may be repeated
  --demo            a scripted call instead of real audio; works without Windows
  --help";

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let script = Script::take(&mut args)?;
    let mut opts = Options::default();
    let mut softphone = SoftphoneConfig::default();
    let (mut as_json, mut demo, mut limit_ms, mut tier) = (false, false, u64::MAX, None);
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or_else(|| anyhow::anyhow!("{a} needs a value"));
        match a.as_str() {
            "--json" => as_json = true,
            "--demo" => demo = true,
            "--save-wav" => opts.save_wav = Some(PathBuf::from(value()?)),
            "--for" => limit_ms = (value()?.parse::<f64>()? * 1000.0) as u64,
            "--exclude" => softphone.excluded_process_names.push(value()?),
            "--only" => {
                softphone.process_names.push(value()?);
                softphone.detection = sentinel_core::config::DetectionMode::Configured;
            }
            "--tier" => {
                tier = Some(match value()?.to_ascii_uppercase().as_str() {
                    "A" => CaptureTier::A,
                    "B" => CaptureTier::B,
                    other => anyhow::bail!("--tier {other}: expected A or B"),
                })
            }
            "--help" | "-h" | "/?" => {
                println!("{HELP}");
                return Ok(());
            }
            other => anyhow::bail!("unknown option {other}; try --help"),
        }
    }
    if !as_json {
        opts.level_every_ms = 5_000; // a person reads this
    }
    if let Some(dir) = &opts.save_wav {
        std::fs::create_dir_all(dir)?;
    }

    let detected = sentinel_capture::tier::detect();
    if let Some(t) = tier.or(detected.tier()) {
        opts.tier = t;
    } else if let (TierDetection::Unsupported { reason, .. }, false) = (&detected, demo) {
        anyhow::bail!("this PC cannot capture calls: {reason}");
    }

    let start = mono_ms();
    let now = move || (mono_ms() - start) as u64;
    let report = move |(name, details): Event| {
        let t = now();
        let line = if as_json {
            let mut v = json!({ "t_ms": t, "mono_ms": mono_ms(), "event": name });
            if let (Some(all), Some(more)) = (v.as_object_mut(), details.as_object()) {
                all.extend(more.clone());
            }
            v.to_string()
        } else {
            let clock = format!("{:02}:{:02}:{:02}.{:03}", t / 3_600_000, t / 60_000 % 60, t / 1000 % 60, t % 1000);
            format!("{clock}  {:<20} {}", name.replace('_', " "), plain(&details))
        };
        // A closed pipe means nobody is listening any more.
        if writeln!(std::io::stdout(), "{line}").is_err() {
            std::process::exit(0);
        }
    };

    let (monitor, source) = if demo {
        let script = if script.is_empty() {
            Script::take(&mut "--talk 6 --quiet 12 --talk 4 --hangup --idle 5".split(' ').map(String::from).collect())?
        } else {
            script
        };
        limit_ms = limit_ms.min(script.duration_ms() + 5_000);
        let clock: platform::ScriptClock = Arc::new(now);
        (
            Box::new(ScriptedMonitor { script: script.clone(), clock: clock.clone() }) as Box<_>,
            Box::new(ScriptedSource::new(script, clock)) as Box<_>,
        )
    } else {
        #[cfg(windows)]
        let _com = sentinel_capture::windows::ComGuard::new()?;
        #[cfg(windows)]
        std::mem::forget(_com); // for as long as the process runs
        platform::open(&softphone, opts.tier)?
    };

    report((
        "watching",
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os_build": detected.os_build(),
            "tier": opts.tier.as_str(),
        }),
    ));
    let mut engine = Engine::new(opts, monitor, source);
    let mut usage = Usage::default();
    while now() < limit_ms {
        engine.tick(now()).into_iter().for_each(report);
        if let Some(ev) = usage.due(now()) {
            report(ev);
        }
        engine.wait();
    }
    engine.finish(now()).into_iter().for_each(report);
    report(("stopped", json!({})));
    Ok(())
}

/// `key=value` pairs, nested objects flattened.
fn plain(v: &serde_json::Value) -> String {
    let Some(o) = v.as_object() else { return String::new() };
    o.iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| match v {
            serde_json::Value::Object(_) => format!("{k}[{}]", plain(v)),
            serde_json::Value::String(s) => format!("{k}={s}"),
            _ => format!("{k}={v}"),
        })
        .collect::<Vec<_>>()
        .join("  ")
}

/// This process's own footprint, every ten seconds.
#[derive(Default)]
struct Usage {
    next_ms: u64,
    #[cfg(windows)]
    last: Option<(u64, u64)>,
}

impl Usage {
    fn due(&mut self, now_ms: u64) -> Option<Event> {
        if now_ms < self.next_ms {
            return None;
        }
        self.next_ms = now_ms + 10_000;
        #[cfg(windows)]
        {
            let me = std::process::id();
            let p = sentinel_probe::win::proc::all().ok()?.into_iter().find(|p| p.pid == me)?;
            let (at, cpu) = self.last.replace((now_ms, p.cpu_ms)).unwrap_or((now_ms, p.cpu_ms));
            let mb = |b: u64| (b as f64 / 104_857.6).round() / 10.0;
            Some((
                "own_usage",
                json!({
                    "private_working_set_mb": mb(p.private_ws),
                    "working_set_mb": mb(p.ws),
                    "private_bytes_mb": mb(p.private_bytes),
                    "cpu_percent_of_a_core":
                        (now_ms > at).then(|| (p.cpu_ms - cpu) as f64 * 100.0 / (now_ms - at) as f64),
                    "handles": p.handles,
                }),
            ))
        }
        #[cfg(not(windows))]
        None
    }
}
