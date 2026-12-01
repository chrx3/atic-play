//! Helpers for the tests: a tiny HTTP server that honours range requests, and the fixtures.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// The bytes of a file in `tests/fixtures`.
pub fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|err| panic!("no se pudo leer {path}: {err}"))
}

/// Writes interleaved `f32` samples as 16-bit PCM WAV (for tests that need a track longer
/// than the fixtures) and returns its path, in the temp dir.
pub fn write_wav(name: &str, samples: &[f32], channels: u16, rate: u32) -> std::path::PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!("atic-play-{}-{name}", std::process::id()));
    let data: Vec<u8> = samples
        .iter()
        .flat_map(|&sample| {
            let pcm = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            pcm.to_le_bytes()
        })
        .collect();
    let mut wav = Vec::with_capacity(44 + data.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
    wav.extend_from_slice(&(channels * 2).to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    std::fs::write(&path, wav).unwrap_or_else(|err| panic!("no se pudo escribir {}: {err}", path.display()));
    path
}

/// A file served over HTTP.
pub struct Server {
    /// The URL to play.
    pub url: String,
    /// How many requests the server answered.
    requests: Arc<AtomicUsize>,
    /// When not 0, every request is answered with this status and no body.
    status: Arc<AtomicU16>,
    _handle: JoinHandle<()>,
}

impl Server {
    /// How many requests the server answered so far.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }

    /// Makes the server answer every request with `status` (say 403, an expired URL) from now
    /// on. 0 goes back to serving the file.
    pub fn set_status(&self, status: u16) {
        self.status.store(status, Ordering::Relaxed);
    }
}

/// Serves `bytes` over HTTP with support for range requests.
pub fn serve(bytes: Vec<u8>) -> Server {
    serve_as(bytes, "audio.m4a", true)
}

/// Serves `bytes` over HTTP the way a server without range support does: every request, ranged
/// or not, is answered with `200` and the whole file.
pub fn serve_without_ranges(bytes: Vec<u8>) -> Server {
    serve_as(bytes, "audio.m4a", false)
}

/// Serves `bytes` at a URL that ends in `name`, with or without range support.
pub fn serve_as(bytes: Vec<u8>, name: &str, ranges: bool) -> Server {
    let bytes = Arc::new(bytes);
    let requests = Arc::new(AtomicUsize::new(0));
    let status = Arc::new(AtomicU16::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").expect("the socket opens");
    let address = listener.local_addr().expect("the socket has an address");

    let handle = {
        let requests = Arc::clone(&requests);
        let status = Arc::clone(&status);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let bytes = Arc::clone(&bytes);
                let requests = Arc::clone(&requests);
                let status = Arc::clone(&status);
                std::thread::spawn(move || {
                    requests.fetch_add(1, Ordering::Relaxed);
                    serve_one(stream, &bytes, status.load(Ordering::Relaxed), ranges);
                });
            }
        })
    };

    Server { url: format!("http://{address}/{name}"), requests, status, _handle: handle }
}

/// Answers one request, honouring `Range: bytes=a-b` (unless `ranges` is false: then it sends the
/// whole file with `200`), or refuses it with `forced_status` when that is not 0.
fn serve_one(mut stream: std::net::TcpStream, bytes: &[u8], forced_status: u16, ranges: bool) {
    let mut buffer = [0u8; 4096];
    let Ok(read) = stream.read(&mut buffer) else { return };
    if forced_status != 0 {
        let head = format!(
            "HTTP/1.1 {forced_status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
        return;
    }
    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
    if !ranges {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        if stream.write_all(head.as_bytes()).is_ok() {
            let _ = stream.write_all(bytes);
            let _ = stream.flush();
        }
        return;
    }

    let mut start = 0usize;
    let mut end = bytes.len().saturating_sub(1);
    for line in request.lines() {
        // The header names are case insensitive, and the client sends them in lower case.
        let Some((name, value)) = line.split_once(':') else { continue };
        if !name.eq_ignore_ascii_case("range") {
            continue;
        }
        let value = value.trim();
        let Some(value) = value.strip_prefix("bytes=") else { continue };
        let (from, to) = value.split_once('-').unwrap_or((value, ""));
        if let Ok(from) = from.trim().parse() {
            start = from;
        }
        if let Ok(to) = to.trim().parse::<usize>() {
            end = to.min(bytes.len().saturating_sub(1));
        }
    }
    if start >= bytes.len() {
        let head = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        return;
    }
    if start > end {
        start = 0;
    }
    let length = end - start + 1;

    let head = format!(
        "HTTP/1.1 206 Partial Content\r\n\
         Content-Type: audio/mp4\r\n\
         Accept-Ranges: bytes\r\n\
         Content-Range: bytes {start}-{end}/{}\r\n\
         Content-Length: {length}\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let _ = stream.write_all(&bytes[start..=end]);
    let _ = stream.flush();
}
