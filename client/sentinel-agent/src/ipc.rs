//! Agent side of the control pipe.
//!
//! The codec lives in `sentinel_service::ipc::codec` and both processes link it, so
//! the framing cannot drift between them. This is only the transport.

use sentinel_service::ipc::codec::{Request, Response};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum IpcClientError {
    #[error("the service is not running or the pipe is not reachable")]
    Unavailable,
    #[error("ipc error: {0}")]
    Io(String),
    #[error("the service replied with {code}: {message}")]
    Service { code: String, message: String },
    #[error("unexpected reply to this request")]
    Unexpected,
}

/// A connection to the service's pipe.
pub trait ServiceClient: Send + Sync {
    fn request(&self, req: Request) -> Result<Response, IpcClientError>;
}

/// Never reaches a service. Used off Windows and in `--headless`, where the agent
/// falls back to reading its own config.
pub struct NullServiceClient;

impl ServiceClient for NullServiceClient {
    fn request(&self, _req: Request) -> Result<Response, IpcClientError> {
        Err(IpcClientError::Unavailable)
    }
}

/// How long to wait for the service to answer. The service does no I/O to serve
/// `GetConfig`, so anything slower than this means it is wedged and the agent is
/// better off continuing on cached state than blocking its own loop: that loop is what
/// uploads, and what notices that this device has been revoked.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(windows)]
pub use win::PipeServiceClient;

#[cfg(windows)]
mod win {
    use super::*;
    use sentinel_service::ipc::codec::{self, FrameReader, PIPE_CLIENT_ACCESS, PIPE_NAME};
    use std::io::{Read, Write};
    use std::time::Instant;
    use windows::core::{Owned, PCWSTR};
    use windows::Win32::Foundation::{ERROR_IO_PENDING, ERROR_PIPE_BUSY, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING,
        SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    };
    use windows::Win32::System::Pipes::WaitNamedPipeW;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    pub struct PipeServiceClient;

    /// The connection, opened for overlapped I/O because that is the only kind that can be
    /// given up on.
    struct Pipe {
        handle: Owned<HANDLE>,
        done: Owned<HANDLE>,
        deadline: Instant,
    }

    impl Pipe {
        /// Start an operation with `start` and see it through, or cancel it at the deadline.
        fn finish(
            &self,
            start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
        ) -> std::io::Result<usize> {
            let mut op = OVERLAPPED { hEvent: *self.done, ..Default::default() };
            let mut n = 0u32;
            unsafe {
                if let Err(e) = start(*self.handle, &mut op) {
                    if e.code() != ERROR_IO_PENDING.to_hresult() {
                        return Err(std::io::Error::other(e));
                    }
                }
                let left = self.deadline.saturating_duration_since(Instant::now());
                let in_time = WaitForSingleObject(op.hEvent, left.as_millis() as u32);
                if in_time != WAIT_OBJECT_0 {
                    let _ = CancelIoEx(*self.handle, Some(&op));
                }
                // Waits, also after cancelling: until then the kernel may still write to
                // `op` and to the caller's buffer.
                GetOverlappedResult(*self.handle, &op, &mut n, true)
                    .map_err(std::io::Error::other)?;
            }
            Ok(n as usize)
        }
    }

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.finish(|h, op| unsafe { ReadFile(h, Some(buf), None, Some(op)) })
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.finish(|h, op| unsafe { WriteFile(h, Some(buf), None, Some(op)) })
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn open() -> Result<Pipe, IpcClientError> {
        let done = unsafe { CreateEventW(None, true, false, None).map(|h| Owned::new(h)) }
            .map_err(|e| IpcClientError::Io(e.to_string()))?;
        let name: Vec<u16> = PIPE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
        // The service serves a bounded number of instances. ERROR_PIPE_BUSY means all
        // of them are in use right now, not that the service is gone — WaitNamedPipeW
        // is the documented way to queue for the next one, and treating busy as
        // "unavailable" would make the agent fall back to cached config every time
        // two threads asked at once.
        for _ in 0..3 {
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    PIPE_CLIENT_ACCESS,
                    FILE_SHARE_MODE(0),
                    None,
                    OPEN_EXISTING,
                    // Whoever is at the other end may see who we are, not act as us.
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            };
            match handle {
                Ok(h) => {
                    let handle = unsafe { Owned::new(h) };
                    return Ok(Pipe { handle, done, deadline: Instant::now() + REQUEST_TIMEOUT });
                }
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => unsafe {
                    let _ = WaitNamedPipeW(PCWSTR(name.as_ptr()), 2_000);
                },
                Err(_) => return Err(IpcClientError::Unavailable),
            }
        }
        Err(IpcClientError::Unavailable)
    }

    impl ServiceClient for PipeServiceClient {
        fn request(&self, req: Request) -> Result<Response, IpcClientError> {
            let mut pipe = open()?;
            let frame = codec::encode(&req).map_err(|e| IpcClientError::Io(e.to_string()))?;
            pipe.write_all(&frame).map_err(|e| IpcClientError::Io(e.to_string()))?;

            let mut reader = FrameReader::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = pipe.read(&mut chunk).map_err(|e| IpcClientError::Io(e.to_string()))?;
                if n == 0 {
                    return Err(IpcClientError::Unavailable);
                }
                reader.feed(&chunk[..n]);
                if let Some(body) =
                    reader.next_frame().map_err(|e| IpcClientError::Io(e.to_string()))?
                {
                    let response: Response =
                        codec::decode(&body).map_err(|e| IpcClientError::Io(e.to_string()))?;
                    return match response {
                        Response::Error { code, message } => {
                            Err(IpcClientError::Service { code, message })
                        }
                        other => Ok(other),
                    };
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_WAIT};

        #[test]
        fn a_service_that_does_not_answer_is_given_up_on_and_one_that_does_is_heard() {
            let name = windows::core::HSTRING::from(PIPE_NAME);
            let server = unsafe {
                let h = CreateNamedPipeW(&name, PIPE_ACCESS_DUPLEX, PIPE_WAIT, 1, 4096, 4096, 0, None);
                assert!(!h.is_invalid());
                Owned::new(h)
            };
            let client = std::thread::spawn(|| {
                let from = Instant::now();
                (PipeServiceClient.request(Request::GetConfig), from.elapsed())
            });
            let (answer, took) = client.join().unwrap();
            assert!(answer.is_err());
            // Windows waits in whole milliseconds, rounded down.
            let least = REQUEST_TIMEOUT - Duration::from_millis(50);
            assert!(took >= least && took < REQUEST_TIMEOUT * 2, "took {took:?}");

            unsafe {
                let _ = windows::Win32::System::Pipes::DisconnectNamedPipe(*server);
            }
            let client = std::thread::spawn(|| PipeServiceClient.request(Request::GetConfig));
            let mut n = 0;
            let mut request = [0u8; 512];
            unsafe {
                let _ = ConnectNamedPipe(*server, None);
                ReadFile(*server, Some(&mut request), Some(&mut n), None).unwrap();
                let reply = codec::encode(&Response::Ok).unwrap();
                // In two pieces, as a pipe is allowed to deliver it.
                for part in reply.chunks(3) {
                    WriteFile(*server, Some(part), Some(&mut n), None).unwrap();
                }
            }
            assert!(matches!(client.join().unwrap(), Ok(Response::Ok)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_null_client_reports_the_service_as_unavailable() {
        // Off Windows and in --headless there is no service; the agent must fall back
        // to its own config rather than refusing to start.
        let e = NullServiceClient.request(Request::GetConfig).unwrap_err();
        assert!(matches!(e, IpcClientError::Unavailable));
    }

    #[test]
    fn the_pipe_name_is_the_one_the_service_hosts() {
        assert_eq!(
            sentinel_service::ipc::codec::PIPE_NAME,
            r"\\.\pipe\magickvoice-sentinel-v1"
        );
    }
}
