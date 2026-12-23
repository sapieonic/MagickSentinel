//! Shows the widget without the agent: `widget_demo [seconds each] [state...]`, where a
//! state is one of the names below. With none, it goes through all of them.

use sentinel_agent::audio::{Failure, Fault};
use sentinel_agent::widget::WidgetState;
use sentinel_capture::consent::Denied;

const NAMES: [&str; 10] = [
    "signed-out", "not-set-up", "signing-in", "ready", "recording", "recording-b", "offline",
    "blocked", "microphone-off", "last-call-lost",
];

fn state(name: &str) -> Option<WidgetState> {
    let mut s = WidgetState {
        auth_state: "signed_in".into(),
        capture_state: "IDLE".into(),
        tier: Some("A".into()),
        coverage: None,
        call_id: None,
        message: None,
        microphone_settings: false,
        recording: false,
        spool_depth: 0,
    };
    match name {
        "signed-out" => return Some(WidgetState::signed_out("Sign in to start")),
        "not-set-up" => {
            return Some(WidgetState::unavailable(
                "This PC is not set up: no OAuth client id. Ask your administrator to install \
                 Sentinel again with OIDCCLIENTID, OIDCAUTHORIZEENDPOINT and APIBASEURL.",
            ))
        }
        "signing-in" => s.auth_state = "signing_in".into(),
        "ready" => {}
        "recording" => s.recording = true,
        "recording-b" => {
            s.recording = true;
            s.tier = Some("B".into());
        }
        "offline" => s.message = Some("Working offline — recording continues".into()),
        "blocked" => {
            s.capture_state = "BLOCKED".into();
            s.message = Some("Headset not detected".into());
        }
        "microphone-off" => {
            s.capture_state = "BLOCKED".into();
            s.microphone_settings = true;
            s.message = Some(sentinel_agent::audio::denied_message(Denied::User).into());
        }
        "last-call-lost" => {
            s.capture_state = "BLOCKED".into();
            let lost = Failure { fault: Fault::Microphone, cut: false };
            s.message = Some(lost.message().into());
        }
        _ => return None,
    }
    Some(s)
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use sentinel_agent::widget::{native::NativeWidget, position::DEFAULT_RECT, HostCall, WidgetShell};
    use std::time::{Duration, Instant};

    let mut args = std::env::args().skip(1).peekable();
    let seconds = args.peek().and_then(|a| a.parse().ok());
    if seconds.is_some() {
        args.next();
    }
    let mut names: Vec<String> = args.collect();
    if names.is_empty() {
        names = NAMES.map(String::from).to_vec();
    }

    let mut widget = NativeWidget::create(DEFAULT_RECT)?;
    for name in &names {
        let state = state(name).ok_or_else(|| anyhow::anyhow!("states: {}", NAMES.join(" ")))?;
        let until = Instant::now() + Duration::from_secs(seconds.unwrap_or(5));
        println!("{name}");
        while Instant::now() < until {
            // As often as the agent does.
            widget.post_state(&state)?;
            for call in widget.drain_host_calls() {
                println!("  {call:?}");
                if call == HostCall::Shutdown {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    println!("{:?}", widget.position());
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    println!("the widget is Windows-only; its states are {}", NAMES.join(" "));
    assert!(NAMES.iter().all(|n| state(n).is_some()));
}
