//! Port of AudioHub's RTSP.swift: RTSP over one TCP connection with a persistent
//! read loop. Responses are routed to requests by CSeq, so late responses can never
//! be mistaken for another request's answer.

use std::collections::HashMap;
use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

#[derive(Debug)]
pub enum RtspError {
    Timeout(String),
    Status(i32, String),
    Closed,
    Protocol(String),
}

impl std::fmt::Display for RtspError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            RtspError::Timeout(m) => write!(f, "RTSP {} timed out", m),
            RtspError::Status(c, m) => write!(f, "RTSP {} -> {}", m, c),
            RtspError::Closed => write!(f, "RTSP connection closed"),
            RtspError::Protocol(s) => write!(f, "RTSP protocol error: {}", s),
        }
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: i32,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub cseq: Option<i32>,
}

pub enum ParseResult {
    Incomplete,
    Invalid,
    Response(Response, usize),
}

pub struct RtspClient {
    stream: std::net::TcpStream,
    rx: mpsc::Receiver<Result<Response, RtspError>>,
    next_cseq: i32,
}

const MAX_RESPONSE_BYTES: usize = 256 * 1024;

impl RtspClient {
    /// Takes ownership of an already-connected TCP stream.
    pub fn connect(stream: std::net::TcpStream) -> Self {
        let (tx, rx) = mpsc::channel();
        stream.set_read_timeout(Some(Duration::from_secs(1))).ok();
        let client = Self { stream: try_clone(&stream), rx, next_cseq: 1 };
        let writer = client.stream.try_clone().unwrap();
        std::thread::spawn(move || read_loop(writer, tx));
        client
    }

        pub fn request(&mut self, method: &str, url: &str, headers: &[(&str, &str)], body: &[u8], timeout: Duration) -> Result<Response, RtspError> {
        let cseq = self.next_cseq;
        self.next_cseq += 1;
        let mut msg = format!("{} {} RTSP/1.0\r\nCSeq: {}\r\n", method, url, cseq);
        for (k, v) in headers {
            let lk = k.to_lowercase();
            if lk != "cseq" && lk != "content-length" {
                msg.push_str(&format!("{}: {}\r\n", k, v));
            }
        }
        if !body.is_empty() {
            msg.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        msg.push_str("\r\n");
        let mut out = msg.into_bytes();
        out.extend_from_slice(body);
        use std::io::Write;
        self.stream.write_all(&out).map_err(|_| RtspError::Closed)?;

        // Wait for the response carrying this CSeq; skip/drop others.
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if std::time::Instant::now() > deadline { return Err(RtspError::Timeout(method.to_string())); }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(resp)) => {
                    if resp.cseq == Some(cseq) {
                        if resp.status != 200 { return Err(RtspError::Status(resp.status, method.to_string())); }
                        return Ok(resp);
                    }
                    // late response: dropped
                }
                Ok(Err(e)) => return Err(e),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(RtspError::Closed),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}

fn try_clone(s: &std::net::TcpStream) -> std::net::TcpStream { s.try_clone().unwrap() }

fn read_loop(stream: std::net::TcpStream, tx: mpsc::Sender<Result<Response, RtspError>>) {
    let mut stream = stream;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => { let _ = tx.send(Err(RtspError::Closed)); return; }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                loop {
                    match parse(&buf) {
                        ParseResult::Incomplete => break,
                        ParseResult::Invalid => { let _ = tx.send(Err(RtspError::Protocol("unparseable response".into()))); return; }
                        ParseResult::Response(r, consumed) => {
                            buf.drain(..consumed);
                            if buf.len() > MAX_RESPONSE_BYTES {
                                let _ = tx.send(Err(RtspError::Protocol("oversized response".into())));
                                return;
                            }
                            if tx.send(Ok(r)).is_err() { return; }
                        }
                    }
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => { let _ = tx.send(Err(RtspError::Closed)); return; }
        }
    }
}

fn content_length(values: &[String]) -> Option<usize> {
    let first = match values.first() { Some(f) => f, None => return Some(0) };
    if !values.iter().all(|v| v == first) { return None; }
    if first.is_empty() || first.len() > 10 || !first.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let n: usize = first.parse().ok()?;
    if n > MAX_RESPONSE_BYTES { return None; }
    Some(n)
}

fn is_plain_number(s: &str) -> bool {
    !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parses one response from the start of `d`. Headers are text, body may be binary.
pub fn parse(d: &[u8]) -> ParseResult {
    let end = match find_double_crlf(d) { Some(i) => i, None => return ParseResult::Incomplete };
    let head = match std::str::from_utf8(&d[..end]) { Ok(s) => s, Err(_) => return ParseResult::Invalid };
    let mut lines = head.lines();
    let status_line: Vec<&str> = lines.next().unwrap_or("").split(' ').collect();
    if status_line.len() < 2 || !status_line[0].starts_with("RTSP/") { return ParseResult::Invalid; }
    let code: i32 = match status_line[1].parse() { Ok(c) => c, Err(_) => return ParseResult::Invalid };
    let mut headers = HashMap::new();
    let mut length_values: Vec<String> = Vec::new();
    let mut cseq_values: Vec<String> = Vec::new();
    for l in lines {
        if let Some(c) = l.find(':') {
            let name = l[..c].to_lowercase();
            let value = l[c + 1..].trim().to_string();
            if name == "content-length" { length_values.push(value.clone()); }
            if name == "cseq" { cseq_values.push(value.clone()); }
            headers.insert(name, value);
        }
    }
    let length = match content_length(&length_values) { Some(n) => n, None => return ParseResult::Invalid };
    if cseq_values.len() > 1 || !cseq_values.iter().all(|v| is_plain_number(v)) { return ParseResult::Invalid; }
    let cseq = cseq_values.first().and_then(|v| v.parse().ok());
    let body_start = end + 4;
    if d.len() - body_start < length { return ParseResult::Incomplete; }
    let body = d[body_start..body_start + length].to_vec();
    ParseResult::Response(Response { status: code, headers, body, cseq }, body_start + length)
}

fn find_double_crlf(d: &[u8]) -> Option<usize> {
    d.windows(4).position(|w| w == b"\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_response() {
        let raw = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nServer: Darwin/1.0\r\nContent-Length: 4\r\n\r\nbody";
        match parse(raw) {
            ParseResult::Response(r, consumed) => {
                assert_eq!(r.status, 200);
                assert_eq!(r.cseq, Some(1));
                assert_eq!(r.body, b"body");
                assert_eq!(consumed, raw.len());
            }
            _ => panic!("expected response"),
        }
    }

    #[test]
    fn incomplete_when_no_header_end() {
        assert!(matches!(parse(b"RTSP/1.0 200 OK\r\nCSeq: 1"), ParseResult::Incomplete));
    }

    #[test]
    fn content_length_rules() {
        assert_eq!(content_length(&[]), Some(0));
        assert_eq!(content_length(&["12".to_string()]), Some(12));
        assert_eq!(content_length(&["12".to_string(), "12".to_string()]), Some(12));
        assert_eq!(content_length(&["12".to_string(), "13".to_string()]), None);
        assert_eq!(content_length(&["-5".to_string()]), None);
        assert_eq!(content_length(&["abc".to_string()]), None);
    }
}



