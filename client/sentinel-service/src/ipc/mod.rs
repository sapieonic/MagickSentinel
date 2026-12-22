//! IPC between the SYSTEM service and the user-session agent.
//!
//! [`codec`] is the shared definition — both processes link it, so the wire format
//! cannot drift between them. [`crate::windows::pipe`] is the service-side transport.

pub mod codec;

pub use codec::{
    decode, encode, ConfigSnapshot, FrameReader, HealthReport, IpcError, Request, Response,
    UpdateStatus, MAX_FRAME_BYTES, PIPE_NAME, PIPE_SDDL,
};

/// The event the service sets to ask the agent in `session_id` to finish what it is
/// recording and exit.
///
/// An event because session 0 cannot send a window message to another session, and an
/// agent that is simply terminated for an upgrade loses the end of the call it is on.
pub fn stop_event_name(session_id: u32) -> String {
    format!(r"Global\MagickVoiceSentinel.Stop.{session_id}")
}
