//! Which application is on a call right now.
//!
//! Windows has no "a call started" event. What every calling application has in
//! common, a standalone softphone and a browser tab alike, is that it holds an active
//! audio session on a **capture** endpoint, and that it normally has another on a
//! render endpoint. [`CallMonitor`] reports that; the detector in
//! `sentinel_core::state` decides what it means.
//!
//! Watching sessions opens no stream and reads no audio, so an idle desktop costs a
//! few COM calls a second and records nothing.

use crate::device::DeviceId;
use crate::source::Result;

/// The application a call signal refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallApp {
    /// Root of the application's process tree. For a browser the audio session belongs
    /// to a utility child process; this is the ancestor with the same executable name,
    /// which is what tier A process loopback must target to cover the whole tree.
    pub pid: u32,
    /// Executable file name, e.g. `chrome.exe`. Never a window title: those carry
    /// borrower names and must not reach a log.
    pub process_name: String,
    /// The endpoint whose microphone the application has open.
    pub mic_endpoint: DeviceId,
    /// The endpoint it is playing on, once it is.
    pub render_endpoint: Option<DeviceId>,
}

/// What the monitor sees at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallSignal {
    /// The application holding the microphone, if any that counts as a call does.
    pub app: Option<CallApp>,
    /// Whether audio is playing that may be that application's. Another program that began
    /// to play after the microphone was taken counts, because it may do so on the
    /// application's behalf, and without it a call could go unnoticed.
    pub rendering: bool,
    /// Whether the application itself is playing, or a program related to it. On tier B
    /// everything else that is heard is not the call; see [`crate::foreign`].
    pub plays_itself: bool,
}

impl CallSignal {
    pub fn mic_active(&self) -> bool {
        self.app.is_some()
    }
}

/// Reports which application is on a call. Implemented over WASAPI session enumeration
/// on Windows and by a script in tests.
pub trait CallMonitor {
    fn poll(&mut self) -> Result<CallSignal>;
}
