//! The WebSocket transport for `WSS /v1/ingest`.
//!
//! mTLS with the device certificate plus `Authorization: Bearer <id token>`
//! (wire.md section 1). The gateway derives `tenant_id` and `device_id` from the
//! **certificate** and `user_uid` from the **token**, and closes with `4403` if the
//! two disagree — so both have to be right and neither can substitute for the other.
//!
//! Every wait has a limit: the network thread also sends the heartbeat and answers the
//! widget, and a gateway behind a firewall that drops packets must not hold it for
//! minutes.
//!
//! Synchronous, because the uplink is one socket doing one thing and an async runtime
//! would buy nothing. [`Transport`] is a trait so the uplink can be driven against an
//! in-process fake gateway in CI.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::Message;

/// Sub-protocol the gateway expects.
pub const SUBPROTOCOL: &str = "sentinel.v1";

/// Limit on reaching the gateway, across all its addresses.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Limit on each read and write of the TLS and WebSocket handshakes, and on each write
/// afterwards.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Close codes from wire.md section 1.
pub mod close {
    /// Token expired or invalid: refresh and reconnect.
    pub const TOKEN_INVALID: u16 = 4401;
    /// Device revoked, tenant mismatch, or role not permitted. Terminal until an
    /// operator acts: the client MUST stop capture within 60 s.
    pub const FORBIDDEN: u16 = 4403;
    /// Idle timeout — no frames for 120 s. Reconnect lazily.
    pub const IDLE: u16 = 4408;
    /// Too many connections for this device. Back off; do not spin.
    pub const TOO_MANY: u16 = 4429;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Text(String),
    Binary(Vec<u8>),
    Closed { code: Option<u16> },
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("the connection was closed with code {0:?}")]
    Closed(Option<u16>),
    #[error("transport error: {0}")]
    Io(String),
}

/// One connection to the ingest endpoint.
pub trait Transport: Send {
    fn send_text(&mut self, s: &str) -> Result<(), TransportError>;
    fn send_binary(&mut self, b: &[u8]) -> Result<(), TransportError>;
    /// Read the next message, or `None` if `timeout` elapsed with nothing to read.
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, TransportError>;
    fn close(&mut self) -> Result<(), TransportError>;
}

/// Everything needed to open the socket.
#[derive(Clone)]
pub struct ConnectParams {
    /// `wss://…/v1/ingest` in production; `ws://…` is accepted only against a
    /// loopback address, for the CI gateway.
    pub url: String,
    pub bearer_token: String,
    /// From [`tls_config`]. `None` only for the loopback test gateway.
    pub tls: Option<Arc<rustls::ClientConfig>>,
}

/// The device's mTLS credential, as the transport needs it.
///
/// A rustls `CertifiedKey` rather than a pair of PEM buffers, because on Windows there
/// is no private key to put in a buffer: it is a non-exportable CNG key and the only
/// thing this process can do with it is ask it to sign. `sentinel_agent::device` builds
/// this from the enrolled certificate and a signer that delegates to `NCryptSignHash`,
/// and the same shape carries the development software key without a second code path.
#[derive(Clone)]
pub struct ClientCertificate {
    pub certified_key: Arc<rustls::sign::CertifiedKey>,
}

impl std::fmt::Debug for ClientCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The certificate bytes do not belong in a log line and the key must never be
        // formattable at all.
        f.debug_struct("ClientCertificate")
            .field("chain_len", &self.certified_key.cert.len())
            .finish()
    }
}

/// Reject a plaintext WebSocket to anything that is not loopback.
///
/// The audio on this socket is call recordings and the header carries a bearer token.
/// A misconfigured `ws://` base URL must fail loudly at connect time rather than
/// quietly shipping both in the clear across a BPO's LAN.
pub fn validate_url(url: &str) -> Result<(), TransportError> {
    if url.starts_with("wss://") {
        return Ok(());
    }
    if let Some(rest) = url.strip_prefix("ws://") {
        let host = rest.split(['/', ':']).next().unwrap_or("");
        if host == "127.0.0.1" || host == "localhost" || host == "[::1]" {
            return Ok(());
        }
        return Err(TransportError::Connect(format!(
            "refusing an unencrypted uplink to {host}: audio and the bearer token \
             would cross the network in the clear"
        )));
    }
    Err(TransportError::Connect(format!("unsupported uplink scheme in {url}")))
}

/// The real transport.
pub struct WsTransport {
    socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
}

impl WsTransport {
    pub fn connect(params: &ConnectParams) -> Result<Self, TransportError> {
        validate_url(&params.url)?;

        let mut request = params
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| TransportError::Connect(e.to_string()))?;
        {
            let headers = request.headers_mut();
            headers.insert(
                "Authorization",
                format!("Bearer {}", params.bearer_token)
                    .parse()
                    .map_err(|_| TransportError::Connect("malformed bearer token".into()))?,
            );
            headers.insert(
                "Sec-WebSocket-Protocol",
                SUBPROTOCOL
                    .parse()
                    .map_err(|_| TransportError::Connect("bad subprotocol".into()))?,
            );
        }

        let connector = match &params.tls {
            Some(tls) => tungstenite::Connector::Rustls(tls.clone()),
            None if params.url.starts_with("ws://") => tungstenite::Connector::Plain,
            None => return Err(TransportError::Connect("no TLS configuration".into())),
        };

        let stream = dial(&host_port(&params.url)?)?;
        // The defaults set aside 128 KB in each direction before a byte has moved. What
        // comes back is acks.
        let config = tungstenite::protocol::WebSocketConfig::default()
            .read_buffer_size(4 << 10)
            .write_buffer_size(4 << 10)
            .max_write_buffer_size(1 << 20)
            .max_message_size(Some(256 << 10))
            .max_frame_size(Some(256 << 10));
        let (socket, _response) =
            tungstenite::client_tls_with_config(request, stream, Some(config), Some(connector))
                .map_err(connect_error)?;

        Ok(WsTransport { socket })
    }

    fn stream(&self) -> Option<&TcpStream> {
        match self.socket.get_ref() {
            tungstenite::stream::MaybeTlsStream::Plain(s) => Some(s),
            tungstenite::stream::MaybeTlsStream::Rustls(s) => Some(s.get_ref()),
            _ => None,
        }
    }
}

/// `host:port` for the TCP connect, defaulting the port by scheme.
fn host_port(url: &str) -> Result<String, TransportError> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| TransportError::Connect(format!("malformed url {url}")))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(TransportError::Connect(format!("no host in {url}")));
    }
    if authority.contains(':') {
        Ok(authority.to_string())
    } else if scheme == "wss" {
        Ok(format!("{authority}:443"))
    } else {
        Ok(format!("{authority}:80"))
    }
}

/// TCP connect with an overall limit. `TcpStream::connect` waits for as long as the
/// operating system likes, which on Windows is 21 seconds an address.
fn dial(host_port: &str) -> Result<TcpStream, TransportError> {
    let err = |e: std::io::Error| TransportError::Connect(e.to_string());
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut last = TransportError::Connect(format!("{host_port} has no address"));
    for addr in host_port.to_socket_addrs().map_err(err)? {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, left) {
            Ok(stream) => {
                stream.set_read_timeout(Some(IO_TIMEOUT)).map_err(err)?;
                stream.set_write_timeout(Some(IO_TIMEOUT)).map_err(err)?;
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last = err(e),
        }
    }
    Err(last)
}

/// Tell the two refusals that mean something apart from a gateway that is not there.
///
/// The gateway authenticates before it upgrades, so a bad token or a revoked device can
/// be answered with an HTTP status as well as with a close code.
fn connect_error<R: tungstenite::handshake::HandshakeRole<FinalResult = F>, F>(
    e: tungstenite::HandshakeError<R>,
) -> TransportError {
    match e {
        tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
            match r.status().as_u16() {
                401 => TransportError::Closed(Some(close::TOKEN_INVALID)),
                403 => TransportError::Closed(Some(close::FORBIDDEN)),
                s => TransportError::Connect(format!("the gateway answered {s}")),
            }
        }
        tungstenite::HandshakeError::Failure(e) => TransportError::Connect(e.to_string()),
        // A blocking socket only does this when its timeout passes.
        tungstenite::HandshakeError::Interrupted(_) => {
            TransportError::Connect("the handshake timed out".into())
        }
    }
}

/// The TLS configuration for the ingest socket: the operating system's verdict on the
/// gateway's certificate, and the device certificate as ours.
///
/// Built once and shared by every connection, which also lets a reconnect resume the
/// previous session instead of asking the TPM for another signature.
///
/// `None` for `cert` still encrypts and still verifies; the gateway will refuse the
/// connection, visibly.
pub fn tls_config(
    cert: Option<&ClientCertificate>,
) -> Result<Arc<rustls::ClientConfig>, TransportError> {
    let err = |e: rustls::Error| TransportError::Connect(e.to_string());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone()).map_err(err)?;
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(err)?
        // "Dangerous" is rustls's name for replacing its own verifier. This one is the
        // operating system's.
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));
    let mut config = match cert {
        // `with_client_cert_resolver` and not `with_client_auth_cert`: the latter takes a
        // `PrivateKeyDer`, and the whole point of the device key is that no such thing
        // exists for it. The resolver hands rustls a `CertifiedKey` whose signer is backed
        // by CNG.
        Some(cert) if cert.certified_key.cert.is_empty() => {
            return Err(TransportError::Connect("device certificate chain is empty".into()));
        }
        Some(cert) => builder.with_client_cert_resolver(crate::device::single_identity_resolver(
            cert.certified_key.clone(),
        )),
        None => builder.with_no_client_auth(),
    };
    // One gateway, one session; the default keeps room for 256.
    config.resumption = rustls::client::Resumption::in_memory_sessions(4);
    Ok(Arc::new(config))
}

impl Transport for WsTransport {
    fn send_text(&mut self, s: &str) -> Result<(), TransportError> {
        self.socket
            .send(Message::Text(s.into()))
            .map_err(|e| TransportError::Io(e.to_string()))
    }

    fn send_binary(&mut self, b: &[u8]) -> Result<(), TransportError> {
        self.socket
            .send(Message::Binary(b.to_vec().into()))
            .map_err(|e| TransportError::Io(e.to_string()))
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, TransportError> {
        // A read timeout on the underlying socket is how a synchronous WebSocket gets
        // a bounded `recv`. Without it the uplink thread blocks past the point where
        // it should be sending a heartbeat, and the gateway closes it with 4408.
        if let Some(s) = self.stream() {
            let _ = s.set_read_timeout(Some(timeout));
        }
        match self.socket.read() {
            Ok(Message::Text(t)) => Ok(Some(Incoming::Text(t.to_string()))),
            Ok(Message::Binary(b)) => Ok(Some(Incoming::Binary(b.to_vec()))),
            Ok(Message::Close(frame)) => Ok(Some(Incoming::Closed {
                code: frame.map(|f| u16::from(f.code)),
            })),
            // Ping/pong are handled by tungstenite; surface them as "nothing yet"
            // rather than as a message the uplink has to know about.
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                Ok(Some(Incoming::Closed { code: None }))
            }
            Err(e) => Err(TransportError::Io(e.to_string())),
        }
    }

    fn close(&mut self) -> Result<(), TransportError> {
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_uplinks_are_refused_except_to_loopback() {
        // The socket carries call audio and a bearer token. A ws:// base URL that
        // slipped into tenant config must fail at connect, not ship both in the clear.
        assert!(validate_url("wss://api.sentinel.magickvoice.com/v1/ingest").is_ok());
        assert!(validate_url("ws://127.0.0.1:8080/v1/ingest").is_ok());
        assert!(validate_url("ws://localhost:8080/v1/ingest").is_ok());
        assert!(validate_url("ws://api.sentinel.magickvoice.com/v1/ingest").is_err());
        assert!(validate_url("ws://10.0.0.5:8080/v1/ingest").is_err());
        assert!(validate_url("https://api.example.com/v1/ingest").is_err());
        assert!(validate_url("").is_err());
    }

    #[test]
    fn the_default_port_follows_the_scheme() {
        assert_eq!(host_port("wss://api.example.com/v1/ingest").unwrap(), "api.example.com:443");
        assert_eq!(host_port("ws://127.0.0.1/x").unwrap(), "127.0.0.1:80");
        assert_eq!(host_port("ws://127.0.0.1:9001/x").unwrap(), "127.0.0.1:9001");
        assert!(host_port("not a url").is_err());
    }

    #[test]
    fn a_gateway_that_accepts_and_says_nothing_does_not_hold_the_connect_for_ever() {
        // A captive portal, or a load balancer with nothing behind it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stream = dial(&addr).unwrap();
        assert_eq!(stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
        drop(listener);
        assert!(dial(&addr).is_err());
    }

    #[test]
    fn a_refused_upgrade_says_which_refusal_it_was() {
        use std::io::{Read, Write};
        for (status, code) in [("401 Unauthorized", 4401), ("403 Forbidden", 4403)] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("ws://{}/v1/ingest", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let _ = s.read(&mut [0u8; 2048]);
                write!(s, "HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").unwrap();
            });
            let e = WsTransport::connect(&ConnectParams {
                url,
                bearer_token: "t".into(),
                tls: None,
            })
            .err()
            .expect("refused");
            assert!(matches!(e, TransportError::Closed(Some(c)) if c == code), "{e:?}");
            server.join().unwrap();
        }
    }

    #[test]
    fn the_tls_configuration_can_be_built_without_a_device() {
        assert!(tls_config(None).is_ok());
    }

    #[test]
    fn the_close_codes_match_the_wire_contract() {
        assert_eq!(close::TOKEN_INVALID, 4401);
        assert_eq!(close::FORBIDDEN, 4403);
        assert_eq!(close::IDLE, 4408);
        assert_eq!(close::TOO_MANY, 4429);
    }
}
