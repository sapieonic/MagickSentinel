//! The widget: the one window the person being recorded sees.
//!
//! A small native window (`native.rs`), always on top, that shows whether this PC is
//! recording and offers sign-in, sign-out and the portal. It was going to be a WebView2
//! page; that costs a browser's worth of memory on every desktop to draw two buttons.
//! Whatever needs more room than this has, a call summary or the agent's own figures, is
//! in the portal.
//!
//! Window management sits behind [`WidgetShell`] so that the agent's state machine can be
//! driven headlessly in CI. What the window says is decided in [`view`].

pub mod position;
pub mod view;

#[cfg(windows)]
pub mod native;

use serde::{Deserialize, Serialize};

/// What the agent tells the widget, on every tick.
#[derive(Debug, Clone, PartialEq)]
pub struct WidgetState {
    /// `"signed_out"` | `"signing_in"` | `"signed_in"` | `"unavailable"`, which is signed out
    /// with no way to sign in.
    pub auth_state: String,
    /// `CallState::as_str()`.
    pub capture_state: String,
    /// `"A"` | `"B"` | null. Tier B shows a distinct indicator (spec 3, mitigation 3).
    pub tier: Option<String>,
    /// Today's capture coverage, 0–100, or null before the first reconciliation.
    pub coverage: Option<f32>,
    /// The call in progress, if any.
    pub call_id: Option<String>,
    /// Shown verbatim, so that the agent is told what to fix rather than that something
    /// went wrong. Not only for a blocked agent: see `capture_state` for that.
    pub message: Option<String>,
    /// What `message` complains of can be put right in Windows' microphone settings.
    pub microphone_settings: bool,
    /// Drives the non-dismissible recording indicator required by spec 12.4.
    pub recording: bool,
    /// Unacked segments on disk.
    pub spool_depth: u64,
}

impl WidgetState {
    /// Signing in cannot work until somebody else has acted. `message` says who.
    pub fn unavailable(message: &str) -> Self {
        WidgetState { auth_state: "unavailable".into(), ..Self::signed_out(message) }
    }

    pub fn signed_out(message: &str) -> Self {
        WidgetState {
            auth_state: "signed_out".into(),
            capture_state: "BLOCKED".into(),
            tier: None,
            coverage: None,
            call_id: None,
            message: Some(message.into()),
            microphone_settings: false,
            recording: false,
            spool_depth: 0,
        }
    }
}

/// Something the person, or Windows, asked for through the widget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCall {
    SignIn,
    /// Already confirmed, if there was a recording to end.
    SignOut,
    OpenMicrophoneSettings,
    /// Resolve against the portal origin after [`validate_portal_path`].
    OpenPortal { path: String },
    /// Close the call being recorded and exit the process, within a few seconds: the
    /// user is logging off, Windows is shutting down, or the service is stopping for an
    /// upgrade.
    Shutdown,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HostCallError {
    #[error("portal path must be a site-relative path, got {0:?}")]
    UnsafePortalPath(String),
}

/// [`HostCall::OpenPortal`] takes a path, never a URL.
///
/// It is resolved against the configured portal origin and handed to the shell to open,
/// and the shell will open anything at all, a `file:` path included.
pub fn validate_portal_path(path: &str) -> Result<(), HostCallError> {
    let bad = !path.starts_with('/')
        || path.starts_with("//")
        || path.contains("://")
        || path.contains('\\')
        || path.contains("..");
    if bad {
        return Err(HostCallError::UnsafePortalPath(path.to_string()));
    }
    Ok(())
}

/// Where the widget sits, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

/// Distance, in pixels, within which the widget snaps to an edge.
pub const SNAP_THRESHOLD: i32 = 24;

/// Snap a dragged window to the nearest work-area edge, and keep it on screen.
///
/// `work_area` is the monitor's work area — the desktop minus the taskbar — not its
/// full bounds. Snapping to the full bounds puts the widget behind the taskbar, where
/// an always-on-top window is still clickable but the agent cannot see the recording
/// indicator, which is the one thing spec 12.4 requires to be visible.
pub fn snap_to_edge(window: Rect, work_area: Rect, threshold: i32) -> Rect {
    let mut x = window.x;
    let mut y = window.y;

    if (window.x - work_area.x).abs() <= threshold {
        x = work_area.x;
    } else if (work_area.right() - window.right()).abs() <= threshold {
        x = work_area.right() - window.width;
    }
    if (window.y - work_area.y).abs() <= threshold {
        y = work_area.y;
    } else if (work_area.bottom() - window.bottom()).abs() <= threshold {
        y = work_area.bottom() - window.height;
    }

    // Clamp last: a monitor that was unplugged, or a resolution change between shifts,
    // can leave a remembered position entirely off the desktop. A widget nobody can
    // see is a widget whose recording indicator nobody can see.
    x = x.clamp(work_area.x, (work_area.right() - window.width).max(work_area.x));
    y = y.clamp(work_area.y, (work_area.bottom() - window.height).max(work_area.y));

    Rect { x, y, ..window }
}

/// Where a widget that was left at `home` belongs now that it is `size` big and the work
/// area is `work`, which was `home_work` when it was left there.
///
/// One that was flush with the right or bottom edge stays flush with it. The rest keep
/// their top left corner, as far as the screen allows.
pub fn reposition(home: Rect, home_work: Rect, size: (i32, i32), work: Rect) -> Rect {
    let (width, height) = size;
    let x = if home.right() == home_work.right() { work.right() - width } else { home.x };
    let y = if home.bottom() == home_work.bottom() { work.bottom() - height } else { home.y };
    snap_to_edge(Rect { x, y, width, height }, work, 0)
}

/// The window the agent drives: `native::NativeWidget` on Windows and
/// [`HeadlessWidget`] everywhere else.
pub trait WidgetShell: Send {
    /// Show this state. Called on every tick, so it must cost nothing when the state has
    /// not changed.
    fn post_state(&mut self, state: &WidgetState) -> anyhow::Result<()>;
    /// Take any host calls that arrived since the last poll.
    fn drain_host_calls(&mut self) -> Vec<HostCall>;
    fn set_position(&mut self, rect: Rect) -> anyhow::Result<()>;
    fn position(&self) -> Rect;
    fn show(&mut self) -> anyhow::Result<()>;
    /// Only a shell with no window honours this. The real one is the recording indicator
    /// and stays.
    fn hide(&mut self) -> anyhow::Result<()>;
}

/// A shell with no window. Used off Windows and by tests; it holds the same state the
/// real one does so the agent's logic is exercised identically.
#[derive(Debug)]
pub struct HeadlessWidget {
    pub last_state: Option<WidgetState>,
    pub pending_calls: Vec<HostCall>,
    pub rect: Rect,
    pub visible: bool,
}

impl Default for HeadlessWidget {
    fn default() -> Self {
        HeadlessWidget {
            last_state: None,
            pending_calls: Vec::new(),
            rect: position::DEFAULT_RECT,
            visible: false,
        }
    }
}

impl WidgetShell for HeadlessWidget {
    fn post_state(&mut self, state: &WidgetState) -> anyhow::Result<()> {
        self.last_state = Some(state.clone());
        Ok(())
    }
    fn drain_host_calls(&mut self) -> Vec<HostCall> {
        std::mem::take(&mut self.pending_calls)
    }
    fn set_position(&mut self, rect: Rect) -> anyhow::Result<()> {
        self.rect = rect;
        Ok(())
    }
    fn position(&self) -> Rect {
        self.rect
    }
    fn show(&mut self) -> anyhow::Result<()> {
        self.visible = true;
        Ok(())
    }
    fn hide(&mut self) -> anyhow::Result<()> {
        self.visible = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: Rect = Rect { x: 0, y: 0, width: 1920, height: 1040 };

    #[test]
    fn open_portal_refuses_anything_that_is_not_a_site_relative_path() {
        for bad in [
            "https://evil.example.com/",
            "//evil.example.com/",
            "file:///C:/Windows/System32/calc.exe",
            "calls/01J8",
            "/../../etc/passwd",
            "/calls\\..\\x",
            "",
        ] {
            assert!(
                validate_portal_path(bad).is_err(),
                "{bad:?} should be refused as a portal path"
            );
        }
        for good in ["/", "/calls", "/calls/01J8ZQ8H2Q7X9K3M4N5P6R7S8T", "/me/stats?tab=ptp"] {
            assert!(validate_portal_path(good).is_ok(), "{good:?} should be accepted");
        }
    }

    #[test]
    fn a_window_near_an_edge_snaps_flush_to_it() {
        let w = Rect { x: 12, y: 900, width: 320, height: 120 };
        let snapped = snap_to_edge(w, WORK, SNAP_THRESHOLD);
        assert_eq!(snapped.x, 0, "the left edge is within the threshold");
        assert_eq!(snapped.y, WORK.height - 120, "so is the bottom");
        assert_eq!((snapped.width, snapped.height), (320, 120), "snapping never resizes");
    }

    #[test]
    fn a_window_in_open_space_is_left_where_the_agent_put_it() {
        let w = Rect { x: 800, y: 400, width: 320, height: 120 };
        assert_eq!(snap_to_edge(w, WORK, SNAP_THRESHOLD), w);
    }

    #[test]
    fn snapping_uses_the_work_area_so_the_widget_does_not_hide_behind_the_taskbar() {
        // Spec 12.4: the recording indicator must be visible. Snapping to the
        // monitor's full bounds instead of the work area puts it under the taskbar.
        let work = Rect { x: 0, y: 0, width: 1920, height: 1040 }; // 1080 minus taskbar
        let w = Rect { x: 1600, y: 1030, width: 320, height: 120 };
        let snapped = snap_to_edge(w, work, SNAP_THRESHOLD);
        assert_eq!(snapped.bottom(), 1040);
        assert!(snapped.bottom() <= work.bottom());
    }

    #[test]
    fn a_position_remembered_from_a_monitor_that_is_gone_is_pulled_back_on_screen() {
        // The agent docked their laptop yesterday and did not today.
        let w = Rect { x: 3000, y: -400, width: 320, height: 120 };
        let snapped = snap_to_edge(w, WORK, SNAP_THRESHOLD);
        assert!(snapped.x >= WORK.x && snapped.right() <= WORK.right());
        assert!(snapped.y >= WORK.y && snapped.bottom() <= WORK.bottom());
    }

    #[test]
    fn a_widget_wider_than_the_work_area_is_pinned_rather_than_placed_negatively() {
        let narrow = Rect { x: 0, y: 0, width: 200, height: 200 };
        let w = Rect { x: 50, y: 50, width: 400, height: 400 };
        let snapped = snap_to_edge(w, narrow, SNAP_THRESHOLD);
        assert_eq!((snapped.x, snapped.y), (0, 0));
    }

    #[test]
    fn the_headless_shell_records_what_the_agent_pushed() {
        let mut w = HeadlessWidget::default();
        assert!(!w.visible);
        w.show().unwrap();
        w.post_state(&WidgetState::signed_out("Sign in to start")).unwrap();
        assert!(w.visible);
        assert_eq!(w.last_state.as_ref().unwrap().auth_state, "signed_out");
        assert!(!w.last_state.as_ref().unwrap().recording);

        w.pending_calls.push(HostCall::SignIn);
        assert_eq!(w.drain_host_calls(), vec![HostCall::SignIn]);
        assert!(w.drain_host_calls().is_empty(), "draining twice yields nothing");
    }

    #[test]
    fn a_widget_in_a_corner_grows_into_the_screen_and_shrinks_back() {
        let corner = Rect { x: 1620, y: 910, width: 300, height: 130 };
        let taller = reposition(corner, WORK, (300, 190), WORK);
        assert_eq!((taller.right(), taller.bottom()), (WORK.right(), WORK.bottom()));
        assert_eq!(reposition(corner, WORK, (300, 130), WORK), corner);
    }

    #[test]
    fn a_widget_in_a_corner_stays_there_when_the_resolution_changes() {
        // An RDP client reconnecting from a laptop.
        let corner = Rect { x: 1620, y: 910, width: 300, height: 130 };
        let small = Rect { x: 0, y: 0, width: 1366, height: 728 };
        let there = reposition(corner, WORK, (300, 130), small);
        assert_eq!((there.right(), there.bottom()), (1366, 728));
        // Placed from where the person left it, not from where it was squeezed to, so
        // going back to the desk undoes it.
        let middle = Rect { x: 1400, y: 300, width: 300, height: 130 };
        assert!(reposition(middle, WORK, (300, 130), small).right() <= 1366);
        assert_eq!(reposition(middle, WORK, (300, 130), WORK), middle);
    }
}
