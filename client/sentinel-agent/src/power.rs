//! Being a good neighbour on a slow machine: what to give back while no call is on.

#[cfg(windows)]
use crate::windows::process as os;

/// The streams have just been closed. Hands freed memory back to Windows and asks for the
/// most economical scheduling. Once per idle spell: doing it on a timer would only make
/// the pages fault back in.
pub fn went_idle() {
    #[cfg(windows)]
    {
        os::set_economy(true);
        os::trim_memory();
    }
}

/// Streams are open. Normal scheduling: a call is no time to be on the slow cores.
pub fn capturing() {
    #[cfg(windows)]
    os::set_economy(false);
}

/// Let the calling thread, which does very little, go ahead of busier ones, so that a
/// machine at full load does not overrun the audio buffers.
pub fn set_audio_thread_priority() {
    #[cfg(windows)]
    os::raise_thread_priority();
}
