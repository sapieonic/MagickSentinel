//! The probe's engine and the scenario checks, end to end, on a simulated clock.

use sentinel_probe::engine::{Engine, Options};
use sentinel_probe::platform::{ScriptClock, ScriptedMonitor, ScriptedSource};
use sentinel_probe::scenario::{judge, App, Dialler, Scenario, Truth, ALL};
use sentinel_probe::script::Script;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

/// Play a script to the engine and collect what it says.
fn play(script: Script, dir: Option<&Path>) -> Vec<Value> {
    let now = Arc::new(AtomicU64::new(0));
    let clock: ScriptClock = {
        let now = now.clone();
        Arc::new(move || now.load(Relaxed))
    };
    let opts = Options { save_wav: dir.map(Into::into), ..Options::default() };
    let mut engine = Engine::new(
        opts,
        Box::new(ScriptedMonitor { script: script.clone(), clock: clock.clone() }),
        Box::new(ScriptedSource::new(script.clone(), clock)),
    );
    let mut out = Vec::new();
    while now.load(Relaxed) < script.duration_ms() + 6_000 {
        let t = now.fetch_add(20, Relaxed) + 20;
        for (name, mut v) in engine.tick(t) {
            v["event"] = json!(name);
            v["mono_ms"] = json!(t as f64);
            out.push(v);
        }
    }
    out
}

fn truth(script: &Script) -> Truth {
    Truth {
        mic: script.mic().iter().map(|&(a, b)| (a as f64, b as f64)).collect(),
        speaker: script.speaker().iter().map(|&(a, b)| (a as f64, b as f64)).collect(),
        far_zero: Some(0.0),
        near_zero: 0.0,
        ..Truth::default()
    }
}

#[test]
fn every_scenario_passes_against_simulated_audio() {
    for s in ALL {
        let mut script = s.script();
        let mut truth = truth(&script);
        match s.app {
            // Nothing holds the microphone, so nothing can start.
            App::Desktop { mic: false, .. } => {
                script = Script::take(&mut vec!["--idle".into(), "8".into()]).unwrap();
            }
            // The scripted application always plays while it is up.
            App::Desktop { speaker: false, .. } => continue,
            App::Browser(_) => truth.far_zero = None,
            App::Desktop { .. } => {}
        }
        let dir = tempfile::tempdir().unwrap();
        let events = play(script, Some(dir.path()));
        for c in judge(s, &events, &truth) {
            assert!(c.ok, "{}: {}\n{events:#?}", s.name, c.what);
        }
    }
}

#[test]
fn the_checks_notice_what_they_are_for() {
    let s = Scenario {
        name: "x",
        app: App::Browser(Dialler::Tidy),
        script: "--talk 6 --hangup",
        calls: &[("hangup", false)],
        extra: false,
    };
    let failing = |events: &[Value], truth: &Truth| {
        judge(&s, events, truth).into_iter().filter(|c| !c.ok).map(|c| c.what).collect::<Vec<_>>()
    };
    let dir = tempfile::tempdir().unwrap();
    let good = play(s.script(), Some(dir.path()));
    let fine = truth(&s.script());
    assert_eq!(failing(&good, &fine), Vec::<String>::new());

    let missed = failing(&[], &fine);
    assert!(missed.iter().any(|w| w.contains("app_detected")), "{missed:?}");
    assert!(missed.iter().any(|w| w.contains("calls as")), "{missed:?}");

    // Near played 150 ms later than the recording shows it.
    let skewed = failing(&good, &Truth { near_zero: 150.0, ..fine.clone() });
    assert!(skewed.len() == 1 && skewed[0].contains("aligned to -1"), "{skewed:?}");

    // Channels the wrong way round.
    let path = good.iter().find_map(|e| e["wav"].as_str()).unwrap();
    let (far, near) = sentinel_probe::analyze::read_call_wav(Path::new(path)).unwrap();
    let mut w = hound::WavWriter::create(path, hound::WavReader::open(path).unwrap().spec()).unwrap();
    for (f, n) in far.iter().zip(&near) {
        w.write_sample(*n).unwrap();
        w.write_sample(*f).unwrap();
    }
    w.finalize().unwrap();
    assert!(failing(&good, &fine).iter().any(|w| w.contains("far channel")));
}

#[test]
fn no_audio_is_written_unless_asked() {
    let s = Script::take(&mut vec!["--talk".into(), "3".into(), "--hangup".into()]).unwrap();
    let events = play(s, None);
    let ended: Vec<_> = events.iter().filter(|e| e["event"] == "call_ended").collect();
    assert_eq!(ended.len(), 1);
    assert!(ended[0].get("wav").is_none());
}
