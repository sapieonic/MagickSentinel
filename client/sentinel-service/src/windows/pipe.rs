//! Named-pipe host for `\\.\pipe\magickvoice-sentinel-v1` (spec 6.1).
//!
//! One thread per connection, byte-mode, synchronous. The agent's traffic is a
//! handful of small messages a minute, so an IOCP design here would be complexity
//! with nothing to show for it.
//!
//! Two Windows details that are easy to get wrong and silent when you do:
//!
//! * **The security descriptor must be attached to the *first* instance.** Every
//!   later instance of a named pipe inherits the first one's ACL, so creating the
//!   first instance with a null `lpSecurityAttributes` gives the pipe the default
//!   descriptor for the LocalSystem token — which denies `BUILTIN\Users` — and every
//!   subsequent `CreateNamedPipeW` that *does* pass a descriptor is ignored. The
//!   agent then gets `ERROR_ACCESS_DENIED` and nothing in the service looks wrong.
//! * **`FILE_FLAG_FIRST_PIPE_INSTANCE`.** Without it, and with somebody else's pipe of this
//!   name already there, we would add an instance to theirs, under their descriptor.
//! * **`PIPE_REJECT_REMOTE_CLIENTS`.** Without it the pipe is reachable over SMB from
//!   another machine by anyone in `BUILTIN\Users` of *that* machine's domain. This is
//!   a local IPC channel; remote clients have no business on it.

use crate::ipc::codec::{self, FrameReader, Request, Response, MAX_FRAME_BYTES, PIPE_NAME, PIPE_SDDL};
use std::io::{Read, Write};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, ERROR_BROKEN_PIPE, ERROR_PIPE_CONNECTED, LocalFree, HLOCAL,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

/// Backing buffer for one pipe instance, in bytes.
const PIPE_BUFFER: u32 = 8 * 1024;

/// Concurrent instances. One per interactive session plus headroom for a session
/// change that overlaps a still-draining connection.
const MAX_INSTANCES: u32 = 8;

/// Handles one request and produces the reply. Implemented by the service body.
///
/// `client_pid` is the process that opened the pipe, from Windows and not from the message.
pub trait RequestHandler: Send + Sync + 'static {
    fn handle(&self, client_pid: Option<u32>, req: Request) -> Response;
}

/// Owns the SDDL-derived security descriptor for the pipe's lifetime.
///
/// The descriptor must outlive every `CreateNamedPipeW` call that references it, and
/// `LocalFree` is the matching deallocator for what
/// `ConvertStringSecurityDescriptorToSecurityDescriptorW` returns.
struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
}

impl PipeSecurity {
    fn from_sddl(sddl: &str) -> windows::core::Result<Self> {
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
        }
        Ok(PipeSecurity { descriptor })
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.descriptor.is_invalid() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.descriptor.0));
            }
        }
    }
}

/// A connected pipe instance, closed on drop.
struct PipeInstance(HANDLE);

impl PipeInstance {
    fn client_pid(&self) -> Option<u32> {
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(self.0, &mut pid) }
            .map_err(|e| tracing::warn!(error = %e, "no process id for a pipe client"))
            .ok()
            .map(|()| pid)
    }
}

// `HANDLE` is a raw pointer, so it is not `Send` by default, but a kernel handle is
// process-wide and safe to use from any thread. The invariant that makes this sound
// is ownership: exactly one `PipeInstance` exists per handle and it is moved — never
// shared — into the thread that services the connection.
unsafe impl Send for PipeInstance {}

impl Drop for PipeInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = DisconnectNamedPipe(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

impl Read for PipeInstance {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut read = 0u32;
        let r = unsafe { ReadFile(self.0, Some(buf), Some(&mut read), None) };
        match r {
            Ok(()) => Ok(read as usize),
            // The agent exiting closes its end; that is an ordinary end of stream,
            // not a failure worth logging at error level on every shift change.
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(0),
            Err(e) => Err(std::io::Error::other(e)),
        }
    }
}

impl Write for PipeInstance {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut written = 0u32;
        unsafe { WriteFile(self.0, Some(buf), Some(&mut written), None) }
            .map_err(std::io::Error::other)?;
        Ok(written as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serve the pipe for the life of the process.
///
/// Nothing in here may end the loop: agents cannot reach their configuration without it.
/// Any user can use up every instance by holding connections open, for one.
pub fn serve<H: RequestHandler>(handler: std::sync::Arc<H>) {
    let unavailable = |e: windows::core::Error| {
        tracing::warn!(error = %e, "control pipe unavailable; retrying");
        std::thread::sleep(std::time::Duration::from_secs(1));
    };
    // The instance the next client will get. Created before the one before it is given
    // away, so that the name is not free for somebody else to take.
    let mut waiting = None;
    while waiting.is_none() {
        waiting = create_instance(true).map_err(unavailable).ok();
    }
    loop {
        if let Err(e) = accept_one(&handler, &mut waiting) {
            unavailable(e);
        }
    }
}

fn create_instance(first: bool) -> windows::core::Result<PipeInstance> {
    let security = PipeSecurity::from_sddl(PIPE_SDDL)?;
    let attrs = security.attributes();
    let mut access = PIPE_ACCESS_DUPLEX;
    if first {
        access |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let handle = unsafe {
        CreateNamedPipeW(
            &windows::core::HSTRING::from(PIPE_NAME),
            access,
            // Byte mode both ways: the length prefix in `ipc::codec` is what delimits
            // messages, so message mode would only add a second framing that can
            // disagree with the first.
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            MAX_INSTANCES,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            Some(&attrs),
        )
    };
    if handle.is_invalid() {
        return Err(windows::core::Error::from_win32());
    }
    Ok(PipeInstance(handle))
}

fn accept_one<H: RequestHandler>(
    handler: &std::sync::Arc<H>,
    waiting: &mut Option<PipeInstance>,
) -> windows::core::Result<()> {
    let instance = match waiting.take() {
        Some(instance) => instance,
        // They were all taken.
        None => create_instance(false)?,
    };

    // ERROR_PIPE_CONNECTED means the client connected between the two calls. It is a
    // success, not a failure.
    match unsafe { ConnectNamedPipe(instance.0, None) } {
        Err(e) if e.code() != ERROR_PIPE_CONNECTED.to_hresult() => return Err(e),
        _ => {}
    }
    *waiting = create_instance(false).ok();

    let handler = handler.clone();
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            if let Err(e) = pump(instance, handler.as_ref()) {
                tracing::debug!(error = %e, "pipe connection ended");
            }
        })
        .map(drop)
        .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))
}

/// Read requests and write replies until the peer goes away.
fn pump<H: RequestHandler>(mut pipe: PipeInstance, handler: &H) -> std::io::Result<()> {
    let client_pid = pipe.client_pid();
    let mut reader = FrameReader::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = pipe.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        reader.feed(&chunk[..n]);
        loop {
            match reader.next_frame() {
                Ok(None) => break,
                Ok(Some(body)) => {
                    let reply = match codec::decode::<Request>(&body) {
                        Ok(req) => handler.handle(client_pid, req),
                        Err(e) => Response::Error {
                            code: "bad_message".into(),
                            message: e.to_string(),
                        },
                    };
                    let bytes = codec::encode(&reply).map_err(std::io::Error::other)?;
                    pipe.write_all(&bytes)?;
                }
                Err(e) => {
                    // A malformed length prefix means the stream is no longer
                    // synchronised; there is no safe point to resume from.
                    tracing::warn!(error = %e, "framing error on the control pipe");
                    return Ok(());
                }
            }
        }
        if reader.buffered() > MAX_FRAME_BYTES {
            tracing::warn!("peer buffered more than one maximum frame without completing it");
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::codec::PIPE_CLIENT_ACCESS;
    use std::os::windows::fs::OpenOptionsExt;

    /// Answers with the process id it was given, in a frame larger than a pipe's buffer.
    struct Echo;
    impl RequestHandler for Echo {
        fn handle(&self, client_pid: Option<u32>, _: Request) -> Response {
            Response::Error { code: "x".repeat(20_000), message: format!("{client_pid:?}") }
        }
    }

    /// The process id the service saw, or `None` while there is no pipe to connect to.
    fn ask() -> Option<String> {
        let mut pipe =
            std::fs::OpenOptions::new().access_mode(PIPE_CLIENT_ACCESS).open(PIPE_NAME).ok()?;
        pipe.write_all(&codec::encode(&Request::GetConfig).unwrap()).unwrap();
        let mut reader = FrameReader::new();
        loop {
            let mut chunk = [0u8; 4096];
            let n = pipe.read(&mut chunk).unwrap();
            assert_ne!(n, 0);
            reader.feed(&chunk[..n]);
            if let Some(body) = reader.next_frame().unwrap() {
                match codec::decode(&body).unwrap() {
                    Response::Error { message, .. } => return Some(message),
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    const CLIENT: &str = "SENTINEL_TEST_PIPE_CLIENT";

    #[test]
    fn a_client_gets_its_answer_and_so_does_the_next() {
        if std::env::var_os(CLIENT).is_some() {
            // The other process, below.
            assert_eq!(ask(), Some(format!("{:?}", Some(std::process::id()))));
            return;
        }
        std::thread::spawn(|| serve(std::sync::Arc::new(Echo)));
        let mut answered = 0;
        for _ in 0..200 {
            if ask().is_none() {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            answered += 1;
            // More than MAX_INSTANCES, so instances really are given back.
            if answered == 20 {
                break;
            }
        }
        assert_eq!(answered, 20);

        // A client in this process could not tell its own id from the server's.
        let other = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "windows::pipe::tests::a_client_gets_its_answer_and_so_does_the_next"])
            .env(CLIENT, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&other.stdout);
        assert!(other.status.success() && said.contains("1 passed"), "{said}");
    }
}
