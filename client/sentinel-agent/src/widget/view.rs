//! What the widget says, and where each part of it goes.
//!
//! Every decision about wording, colour and layout is made here, from a
//! [`WidgetState`] to a [`View`] and a [`Layout`], so that it can be tested without a
//! window. `native.rs` only draws the result.

use super::{HostCall, Rect, WidgetState};

/// Unacknowledged segments, of one second each, before the backlog counts as offline.
/// A healthy uplink during a call always has a few in flight.
const BACKLOG_SEGMENTS: u64 = 30;

/// Which of the header colours to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Recording,
    Ready,
    Busy,
    Offline,
    Blocked,
    SignedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    SignIn,
    SignOut,
    OpenPortal,
    MicrophoneSettings,
}

impl Command {
    pub fn host_call(self) -> HostCall {
        match self {
            Command::SignIn => HostCall::SignIn,
            Command::SignOut => HostCall::SignOut,
            Command::OpenPortal => HostCall::OpenPortal { path: "/".into() },
            Command::MicrophoneSettings => HostCall::OpenMicrophoneSettings,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Button {
    /// `&` marks the access key, as in any Windows control.
    pub label: &'static str,
    pub command: Command,
    /// The thing to do next, drawn to stand out.
    pub primary: bool,
}

/// The widget has room for this many buttons side by side.
pub const MAX_BUTTONS: usize = 2;

/// Everything on the widget. Two states with equal views need no repaint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub tone: Tone,
    pub headline: &'static str,
    /// The capture tier. Tier B is the one that also hears the rest of the PC.
    pub badge: Option<&'static str>,
    pub detail: String,
    pub buttons: Vec<Button>,
}

impl View {
    pub fn of(state: &WidgetState) -> View {
        let signed_in = state.auth_state == "signed_in";
        let message = state.message.as_deref().map(str::trim).filter(|m| !m.is_empty());
        let backlog = state.spool_depth >= BACKLOG_SEGMENTS;
        let tier_b = state.tier.as_deref() == Some("B");

        // Recording first: whatever else is wrong, that is what has to be on screen.
        let (tone, headline, detail) = if state.recording {
            let detail = message.unwrap_or(if tier_b {
                "This call is being recorded, together with any other sound this PC plays."
            } else {
                "This call is being recorded."
            });
            (Tone::Recording, "RECORDING", detail)
        } else if state.auth_state == "signing_in" {
            (Tone::Busy, "Signing in…", message.unwrap_or("Finish signing in in your browser."))
        } else if !signed_in {
            (
                Tone::SignedOut,
                "Not signed in",
                message.unwrap_or("Calls are not recorded until you sign in."),
            )
        } else if state.capture_state == "BLOCKED" {
            (
                Tone::Blocked,
                "Not recording",
                message.unwrap_or("Calls cannot be recorded right now. Tell your supervisor."),
            )
        } else if message.is_some() || backlog {
            // The agent also sends a message while everything still works, so a message
            // alone never means blocked.
            (
                Tone::Offline,
                "Ready, offline",
                message.unwrap_or(
                    "Calls are still recorded. They are kept on this PC and sent when the \
                     connection is back.",
                ),
            )
        } else {
            (Tone::Ready, "Ready", "Listening for calls. Recording starts by itself.")
        };

        let sign_out = Button { label: "Sign &out", command: Command::SignOut, primary: false };
        let portal = Button { label: "Open &portal", command: Command::OpenPortal, primary: false };
        let sign_in = |label| Button { label, command: Command::SignIn, primary: true };
        let buttons = match state.auth_state.as_str() {
            "signed_in" if state.microphone_settings => vec![
                Button {
                    label: "&Microphone settings",
                    command: Command::MicrophoneSettings,
                    primary: true,
                },
                sign_out,
            ],
            "signed_in" => vec![portal, sign_out],
            // Offered again because the browser tab may have been closed.
            "signing_in" => vec![sign_in("Open &sign-in page again")],
            // Nothing the person can press helps. The detail says who can.
            "unavailable" => vec![],
            _ => vec![sign_in("&Sign in")],
        };

        View {
            tone,
            headline,
            badge: match state.tier.as_deref() {
                Some("A") => Some("Tier A"),
                Some("B") => Some("Tier B: mixed audio"),
                _ => None,
            },
            detail: detail.to_string(),
            buttons,
        }
    }

    /// The window's name, which is what a screen reader announces and what an inventory
    /// tool lists.
    pub fn window_name(&self) -> String {
        format!("MagickVoice Sentinel: {}", self.headline)
    }
}

/// `0xRRGGBB`.
pub type Rgb = u32;

/// Header background. The header's text is always [`HEADER_TEXT`].
pub fn header_colour(tone: Tone) -> Rgb {
    match tone {
        Tone::Recording => 0xC50F1F,
        Tone::Ready => 0x0E700E,
        Tone::Busy => 0x0F548C,
        Tone::Offline => 0x8A4B08,
        // Not red: red means one thing on this widget.
        Tone::Blocked => 0x201F1E,
        Tone::SignedOut => 0x605E5C,
    }
}

pub const HEADER_TEXT: Rgb = 0xFFFFFF;
pub const BODY: Rgb = 0xFFFFFF;
pub const BODY_TEXT: Rgb = 0x201F1E;
pub const BORDER: Rgb = 0x8A8886;
pub const PRIMARY: Rgb = 0x0F548C;
pub const PRIMARY_PRESSED: Rgb = 0x0A3A61;
pub const SECONDARY: Rgb = 0xF3F2F1;
pub const SECONDARY_PRESSED: Rgb = 0xD2D0CE;

/// Where each part goes, in physical pixels from the window's top left corner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub width: i32,
    pub height: i32,
    pub header: Rect,
    /// The red-on-air dot, drawn only while recording.
    pub dot: Rect,
    pub headline: Rect,
    pub badge: Rect,
    pub detail: Rect,
    pub buttons: [Rect; MAX_BUTTONS],
}

/// Logical pixels to physical ones.
pub fn scale(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

const WIDTH: i32 = 300;
const PAD: i32 = 12;

/// How wide the detail text may run, which decides how many lines it takes.
pub fn detail_width(dpi: u32) -> i32 {
    scale(WIDTH - 2 * PAD, dpi)
}

/// Lay the widget out around detail text that is `detail_height` physical pixels tall.
///
/// The height follows the text, so that a message telling the agent what to fix is never
/// cut off, and never drops below two lines, so that ordinary changes do not resize it.
pub fn layout(dpi: u32, detail_height: i32, recording: bool, buttons: usize) -> Layout {
    let s = |v| scale(v, dpi);
    let (width, pad) = (s(WIDTH), s(PAD));
    let header = Rect { x: 0, y: 0, width, height: s(36) };
    let dot = Rect { x: pad, y: s(12), width: s(12), height: s(12) };
    let text_left = if recording { dot.right() + s(8) } else { pad };
    let badge_width = s(118);
    let badge =
        Rect { x: width - pad - badge_width, y: s(10), width: badge_width, height: s(17) };
    let headline =
        Rect { x: text_left, y: s(6), width: badge.x - text_left, height: s(24) };
    let detail = Rect {
        x: pad,
        y: header.height + s(8),
        width: detail_width(dpi),
        height: detail_height.clamp(s(34), s(136)),
    };
    let (gap, top, tall) = (s(8), detail.bottom() + s(8), s(28));
    let bottom = if buttons == 0 { detail.bottom() } else { top + tall };
    let count = buttons.clamp(1, MAX_BUTTONS) as i32;
    let each = (detail.width - gap * (count - 1)) / count;
    let button = |i: i32| Rect { x: pad + i * (each + gap), y: top, width: each, height: tall };
    Layout {
        width,
        height: bottom + s(10),
        header,
        dot,
        headline,
        badge,
        detail,
        buttons: [button(0), button(1)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(auth: &str, capture: &str) -> WidgetState {
        WidgetState {
            auth_state: auth.into(),
            capture_state: capture.into(),
            tier: Some("A".into()),
            coverage: None,
            call_id: None,
            message: None,
            microphone_settings: false,
            recording: false,
            spool_depth: 0,
        }
    }

    fn commands(v: &View) -> Vec<Command> {
        v.buttons.iter().map(|b| b.command).collect()
    }

    #[test]
    fn recording_is_shown_whatever_else_is_true() {
        for auth in ["signed_in", "signing_in", "signed_out", "unavailable"] {
            for capture in ["IN_CALL", "WRAP", "BLOCKED"] {
                for message in [None, Some("Working offline — recording continues")] {
                    let v = View::of(&WidgetState {
                        recording: true,
                        message: message.map(str::to_string),
                        spool_depth: 9_999,
                        ..state(auth, capture)
                    });
                    assert_eq!((v.tone, v.headline), (Tone::Recording, "RECORDING"));
                }
            }
        }
    }

    #[test]
    fn nothing_but_recording_claims_to_record() {
        for auth in ["signed_in", "signing_in", "signed_out", "unavailable"] {
            for capture in ["IDLE", "ARMED", "FINALIZE", "BLOCKED"] {
                let v = View::of(&state(auth, capture));
                assert_ne!(v.tone, Tone::Recording);
                assert_ne!(v.headline, "RECORDING");
            }
        }
    }

    #[test]
    fn a_signed_out_agent_is_offered_sign_in_and_told_why_verbatim() {
        let v = View::of(&WidgetState::signed_out("Sign-in did not complete. Try again"));
        assert_eq!(v.tone, Tone::SignedOut);
        assert_eq!(v.detail, "Sign-in did not complete. Try again");
        assert_eq!(commands(&v), [Command::SignIn]);
        assert_eq!(commands(&View::of(&state("signing_in", "BLOCKED"))), [Command::SignIn]);
        // An auth state this build has never heard of must still leave a way in.
        assert_eq!(commands(&View::of(&state("??", "IDLE"))), [Command::SignIn]);
    }

    #[test]
    fn where_signing_in_cannot_work_there_is_no_button_and_it_says_what_to_do() {
        let v = View::of(&WidgetState::unavailable("Contact your administrator"));
        assert_eq!((v.tone, v.headline), (Tone::SignedOut, "Not signed in"));
        assert_eq!(v.detail, "Contact your administrator");
        assert!(v.buttons.is_empty());
    }

    #[test]
    fn a_message_blocks_only_when_capture_is_blocked() {
        let blocked = View::of(&WidgetState {
            message: Some("Headset not detected".into()),
            ..state("signed_in", "BLOCKED")
        });
        assert_eq!((blocked.tone, blocked.headline), (Tone::Blocked, "Not recording"));
        assert_eq!(blocked.detail, "Headset not detected");
        assert_eq!(commands(&blocked), [Command::OpenPortal, Command::SignOut]);

        let denied = View::of(&WidgetState {
            message: Some("Windows does not let apps use the microphone".into()),
            microphone_settings: true,
            ..state("signed_in", "BLOCKED")
        });
        assert_eq!((denied.tone, denied.headline), (Tone::Blocked, "Not recording"));
        assert_eq!(commands(&denied), [Command::MicrophoneSettings, Command::SignOut]);

        let grace = View::of(&WidgetState {
            message: Some("Working offline — recording continues".into()),
            ..state("signed_in", "IDLE")
        });
        assert_eq!(grace.tone, Tone::Offline);
        assert_eq!(commands(&grace), [Command::OpenPortal, Command::SignOut]);
    }

    #[test]
    fn a_few_segments_in_flight_are_not_offline_and_do_not_cause_repaints() {
        let ready = View::of(&state("signed_in", "IDLE"));
        assert_eq!(ready.tone, Tone::Ready);
        let with = |n| View::of(&WidgetState { spool_depth: n, ..state("signed_in", "IDLE") });
        assert_eq!(with(5), ready);
        assert_eq!(with(BACKLOG_SEGMENTS).tone, Tone::Offline);
        assert_eq!(with(400), with(401), "the count must not repaint the widget every second");
    }

    #[test]
    fn tier_b_says_that_it_hears_more_than_the_call() {
        let v = View::of(&WidgetState {
            recording: true,
            tier: Some("B".into()),
            ..state("signed_in", "IN_CALL")
        });
        assert_eq!(v.badge, Some("Tier B: mixed audio"));
        assert!(v.detail.contains("any other sound this PC plays"));
    }

    #[test]
    fn every_state_names_the_window_and_fits_the_buttons_it_has() {
        for auth in ["signed_in", "signing_in", "signed_out", "unavailable"] {
            let v = View::of(&state(auth, "IDLE"));
            assert!(v.window_name().contains(v.headline));
            assert!(v.buttons.len() <= MAX_BUTTONS);
        }
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let luminance = |c: Rgb| {
            let channel = |shift: u32| {
                let v = f64::from((c >> shift) & 0xFF) / 255.0;
                if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_is_readable_on_every_background() {
        use Tone::*;
        for tone in [Recording, Ready, Busy, Offline, Blocked, SignedOut] {
            assert!(contrast(header_colour(tone), HEADER_TEXT) >= 4.5, "{tone:?}");
        }
        for (background, text) in [
            (BODY, BODY_TEXT),
            (PRIMARY, HEADER_TEXT),
            (PRIMARY_PRESSED, HEADER_TEXT),
            (SECONDARY, BODY_TEXT),
            (SECONDARY_PRESSED, BODY_TEXT),
        ] {
            assert!(contrast(background, text) >= 4.5, "{background:06x}");
        }
    }

    #[test]
    fn nothing_overlaps_or_leaves_the_window_at_any_scale() {
        for dpi in [96, 120, 144, 168, 192, 288] {
            for detail_height in [0, 60, 5_000] {
                for count in 0..=MAX_BUTTONS {
                    let l = layout(dpi, detail_height, true, count);
                    assert!(l.dot.right() <= l.headline.x);
                    assert!(l.headline.right() <= l.badge.x);
                    assert!(l.badge.right() < l.width);
                    assert!(l.header.bottom() <= l.detail.y);
                    assert!(l.detail.bottom() <= l.buttons[0].y && l.detail.bottom() < l.height);
                    for b in &l.buttons[..count] {
                        assert!(b.right() < l.width && b.bottom() < l.height);
                    }
                    assert!(count < 2 || l.buttons[0].right() < l.buttons[1].x);
                }
            }
        }
        // Small enough to leave a dialer usable on the smallest screen on a floor.
        let l = layout(96, 0, false, 2);
        assert!(l.width <= 320 && l.height <= 140, "{l:?}");
    }
}
