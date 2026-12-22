//! Just enough HTTP to hand a browser one page and one sound, and to hear back from it.
//! Listens on the loopback interface only.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

pub struct Server {
    pub port: u16,
    /// Bodies the page posted to `/log`, with the shared-clock time each arrived.
    pub log: Receiver<(f64, String)>,
}

/// `files` maps a path such as `/call.html` to a content type and body.
pub fn serve(files: Vec<(String, &'static str, Vec<u8>)>) -> std::io::Result<Server> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let (tx, log) = channel();
    let files = Arc::new(files);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (files, tx) = (files.clone(), tx.clone());
            std::thread::spawn(move || answer(stream, &files, &tx));
        }
    });
    Ok(Server { port, log })
}

fn answer(
    mut stream: TcpStream,
    files: &[(String, &'static str, Vec<u8>)],
    log: &Sender<(f64, String)>,
) -> Option<()> {
    let mut r = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    r.read_line(&mut first).ok()?;
    let target = first.split_whitespace().nth(1)?;
    let path = target.split('?').next()?;
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? <= 2 {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().ok()?;
        }
    }
    let mut body = Vec::new();
    r.take(length.min(65_536) as u64).read_to_end(&mut body).ok()?;
    let (status, kind, content): (_, _, &[u8]) = if path == "/log" {
        let _ = log.send((crate::clock::mono_ms(), String::from_utf8_lossy(&body).into_owned()));
        ("204 No Content", "text/plain", b"")
    } else if let Some(f) = files.iter().find(|f| f.0 == path) {
        ("200 OK", f.1, &f.2)
    } else {
        ("404 Not Found", "text/plain", b"")
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        content.len()
    )
    .ok()?;
    stream.write_all(content).ok()
}
