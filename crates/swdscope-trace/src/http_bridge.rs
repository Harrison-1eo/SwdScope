use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use swdscope_core::{Result, SwdScopeError};

/// Default local HTTP port expected by `ui.perfetto.dev` deep links.
pub const DEFAULT_PERFETTO_PORT: u16 = 9001;

/// Lightweight local HTTP CORS server hosting `/trace.pftrace` so `https://ui.perfetto.dev`
/// can fetch and render SwdScope traces with one click (zero manual upload!).
pub struct PerfettoHttpBridge {
    port: u16,
    token: [u8; 32],
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl PerfettoHttpBridge {
    /// Starts serving `pftrace_bytes` on `127.0.0.1:<preferred_port>` (falling back to an
    /// ephemeral port if `preferred_port` is occupied unless `preferred_port == 0`).
    pub fn start(pftrace_bytes: Vec<u8>, preferred_port: u16) -> Result<Self> {
        let listener = match TcpListener::bind(("127.0.0.1", preferred_port)) {
            Ok(l) => l,
            Err(_) if preferred_port != 0 => TcpListener::bind(("127.0.0.1", 0))
                .map_err(|e| SwdScopeError::Trace(format!("failed to bind HTTP bridge: {e}")))?,
            Err(e) => {
                return Err(SwdScopeError::Trace(format!(
                    "failed to bind HTTP bridge: {e}"
                )));
            }
        };
        let port = listener
            .local_addr()
            .map_err(|e| SwdScopeError::Trace(e.to_string()))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| SwdScopeError::Trace(e.to_string()))?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut token = [0u8; 32];
        getrandom::fill(&mut token).map_err(|e| {
            SwdScopeError::Trace(format!("HTTP bridge token entropy unavailable: {e}"))
        })?;
        let stop_worker = Arc::clone(&stop_flag);
        let payload = Arc::new(pftrace_bytes);
        let active_connections = Arc::new(AtomicUsize::new(0));
        let active_worker = Arc::clone(&active_connections);
        let client_threads = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));
        let client_threads_worker = Arc::clone(&client_threads);

        let worker = thread::Builder::new()
            .name("swdscope-perfetto-http".into())
            .spawn(move || {
                while !stop_worker.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if active_worker.load(Ordering::Relaxed) >= MAX_CONCURRENT_CONNECTIONS {
                                let mut stream = stream;
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                                let _ = stream.write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nRetry-After: 1\r\nAccess-Control-Allow-Origin: https://ui.perfetto.dev\r\nAccess-Control-Allow-Private-Network: true\r\nAccess-Control-Expose-Headers: Retry-After\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            }
                            active_worker.fetch_add(1, Ordering::Relaxed);
                            let payload = Arc::clone(&payload);
                            let stop = Arc::clone(&stop_worker);
                            let active = Arc::clone(&active_worker);
                            let clients = Arc::clone(&client_threads_worker);
                            let token = token;
                            let spawn_result = thread::Builder::new()
                                .name("swdscope-perfetto-client".into())
                                .spawn(move || {
                                    struct ActiveGuard(Arc<AtomicUsize>);
                                    impl Drop for ActiveGuard {
                                        fn drop(&mut self) {
                                            self.0.fetch_sub(1, Ordering::Relaxed);
                                        }
                                    }
                                    let _guard = ActiveGuard(active);
                                    let mut stream = stream;
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream
                                        .set_read_timeout(Some(Duration::from_millis(200)));
                                    let _ = stream
                                        .set_write_timeout(Some(Duration::from_millis(500)));
                                    if let Err(e) = handle_http_connection(
                                        &mut stream,
                                        &payload,
                                        &stop,
                                        port,
                                        &token,
                                    ) && !stop.load(Ordering::Relaxed)
                                    {
                                        eprintln!(
                                            "swdscope-trace: HTTP bridge client error: {e}"
                                        );
                                    }
                                });
                            match spawn_result {
                                Ok(handle) => {
                                    let mut clients = clients
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                    clients.retain(|client| !client.is_finished());
                                    clients.push(handle);
                                }
                                Err(_) => {
                                    active_worker.fetch_sub(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) if stop_worker.load(Ordering::Relaxed) => break,
                        Err(_) => {
                            // Transient accept errors (e.g. reset by a local browser probe)
                            // must not permanently kill the bridge while the app runs.
                            thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
            })?;

        Ok(Self {
            port,
            token,
            stop_flag,
            worker: Some(worker),
            client_threads,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn trace_url(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, self.authorized_path())
    }

    fn authorized_path(&self) -> String {
        format!("/trace.pftrace?token={}", encode_token(&self.token))
    }

    /// Deep link opening Google Perfetto UI directly on this locally served trace.
    pub fn perfetto_ui_url(&self) -> String {
        format!("https://ui.perfetto.dev/#!/?url={}", self.trace_url())
    }
}

impl Drop for PerfettoHttpBridge {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        let clients = {
            let mut clients = self
                .client_threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *clients)
        };
        for client in clients {
            let _ = client.join();
        }
    }
}

const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const MAX_HTTP_REQUEST_DURATION: Duration = Duration::from_secs(3);
const MAX_HTTP_REQUEST_BYTES: usize = 8 * 1024;
/// Minimum total wall-clock budget for writing a complete HTTP response.
/// Slow clients (e.g. Perfetto UI pausing while parsing) may stall far longer
/// than the single 500 ms socket write timeout without losing data.
const MIN_HTTP_RESPONSE_DURATION: Duration = Duration::from_secs(20);
/// One extra second of transfer budget per 512 KiB of response body.
const HTTP_RESPONSE_BUDGET_BYTES_PER_SECOND: usize = 512 * 1024;

fn response_duration(total_bytes: usize) -> Duration {
    let extra_secs = total_bytes.div_ceil(HTTP_RESPONSE_BUDGET_BYTES_PER_SECOND) as u64;
    MIN_HTTP_RESPONSE_DURATION.saturating_add(Duration::from_secs(extra_secs))
}

/// Writes all of `data` while tracking the byte offset explicitly. The socket
/// is in non-blocking mode for response transmission, so `WouldBlock` /
/// `TimedOut` / `Interrupted` simply retry (with a short backoff) until the
/// total response deadline expires or the bridge is stopped. Any fatal error is
/// returned with the exact number of bytes already written for logging.
fn write_all_before(
    stream: &mut std::net::TcpStream,
    data: &[u8],
    stop_flag: &AtomicBool,
    deadline: Instant,
) -> std::io::Result<()> {
    let total = data.len();
    let mut written = 0usize;
    while written < total {
        if stop_flag.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                format!("bridge stopping after writing {written}/{total} bytes"),
            ));
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("response write deadline exceeded after {written}/{total} bytes"),
            ));
        }
        match stream.write(&data[written..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    format!("socket write returned 0 after {written}/{total} bytes"),
                ));
            }
            Ok(n) => written += n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                // Socket send buffer is full or the peer is paused; wait briefly
                // and retry from the exact offset. Also makes shutdown responsive
                // even when a client never reads.
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("write failed after {written}/{total} bytes: {e}"),
                ));
            }
        }
    }
    Ok(())
}

fn handle_http_connection(
    stream: &mut std::net::TcpStream,
    payload: &[u8],
    stop_flag: &AtomicBool,
    port: u16,
    token: &[u8; 32],
) -> std::io::Result<()> {
    // A single read() may only return the first line of the request; keep reading until
    // the header terminator (bounded) so browsers/Perfetto clients always get a response.
    let mut req_buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let deadline = Instant::now() + MAX_HTTP_REQUEST_DURATION;
    let mut header_complete = false;
    let mut too_large = false;
    loop {
        if stop_flag.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }
        let remaining = MAX_HTTP_REQUEST_BYTES.saturating_sub(req_buf.len());
        if remaining == 0 {
            too_large = true;
            break;
        }
        let read_capacity = chunk.len().min(remaining);
        let n = match stream.read(&mut chunk[..read_capacity]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        req_buf.extend_from_slice(&chunk[..n]);
        if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.windows(2).any(|w| w == b"\n\n")
        {
            header_complete = true;
            break;
        }
        if req_buf.len() >= MAX_HTTP_REQUEST_BYTES {
            too_large = true;
            break;
        }
    }
    if req_buf.is_empty() {
        return Ok(());
    }
    // Request headers have been fully read; switch the socket to non-blocking
    // for response writes so partial writes are tracked without SO_SNDTIMEO
    // ambiguity on timeout.
    stream.set_nonblocking(true)?;
    let req_str = String::from_utf8_lossy(&req_buf);
    let first_line = req_str.lines().next().unwrap_or("");
    let method_hint = first_line.split_whitespace().next().unwrap_or("");
    if too_large {
        return write_simple_response(
            stream,
            stop_flag,
            b"431 Request Header Fields Too Large",
            b"request headers too large",
            "",
            method_hint != "HEAD",
        );
    }
    if !header_complete {
        return write_simple_response(
            stream,
            stop_flag,
            b"400 Bad Request",
            b"incomplete HTTP request",
            "",
            method_hint != "HEAD",
        );
    }
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(raw_path), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return write_simple_response(
            stream,
            stop_flag,
            b"400 Bad Request",
            b"malformed HTTP request line",
            "",
            true,
        );
    };
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return write_simple_response(
            stream,
            stop_flag,
            b"400 Bad Request",
            b"unsupported HTTP version",
            "",
            method != "HEAD",
        );
    }
    let path = raw_path.split('?').next().unwrap_or(raw_path);
    let head_end = req_str
        .find("\r\n\r\n")
        .or_else(|| req_str.find("\n\n"))
        .unwrap_or(req_str.len());
    let head = &req_str[..head_end];
    let Some(headers) = parse_request_headers(head) else {
        return write_simple_response(
            stream,
            stop_flag,
            b"400 Bad Request",
            b"malformed HTTP headers",
            "",
            method != "HEAD",
        );
    };
    let hosts = header_values(&headers, "host");
    if hosts.len() > 1 {
        return write_simple_response(
            stream,
            stop_flag,
            b"400 Bad Request",
            b"duplicate Host header",
            "",
            method != "HEAD",
        );
    }
    if !hosts.first().is_some_and(|host| host_allowed(host, port)) {
        return write_simple_response(
            stream,
            stop_flag,
            b"403 Forbidden",
            b"invalid Host header",
            "",
            method != "HEAD",
        );
    }
    let origins = header_values(&headers, "origin");
    if origins.len() > 1 {
        return write_simple_response(
            stream,
            stop_flag,
            b"400 Bad Request",
            b"duplicate Origin header",
            "",
            method != "HEAD",
        );
    }
    if let Some(origin) = origins.first()
        && !origin.eq_ignore_ascii_case("https://ui.perfetto.dev")
    {
        return write_simple_response(
            stream,
            stop_flag,
            b"403 Forbidden",
            b"invalid Origin header",
            "",
            method != "HEAD",
        );
    }

    let cors_headers = "Access-Control-Allow-Origin: https://ui.perfetto.dev\r\n\
                        Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
                        Access-Control-Allow-Headers: *\r\n\
                        Access-Control-Allow-Private-Network: true\r\n\
                        Cache-Control: no-store\r\n\
                        Connection: close\r\n";

    if method == "OPTIONS" {
        let resp = format!("HTTP/1.1 204 No Content\r\n{cors_headers}\r\n");
        let deadline = Instant::now() + response_duration(resp.len());
        return write_all_before(stream, resp.as_bytes(), stop_flag, deadline);
    }

    if (method == "GET" || method == "HEAD") && (path == "/trace.pftrace" || path == "/") {
        let authorized = raw_path
            .split_once('?')
            .and_then(|(_, query)| single_query_value(query, "token"))
            .is_some_and(|provided| token_matches(token, provided));
        if !authorized {
            return write_simple_response(
                stream,
                stop_flag,
                b"401 Unauthorized",
                b"missing or invalid trace token",
                "Access-Control-Allow-Origin: https://ui.perfetto.dev\r\nAccess-Control-Allow-Private-Network: true\r\nCache-Control: no-store\r\n",
                method != "HEAD",
            );
        }
        let header = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: application/octet-stream\r\n\
             Content-Length: {}\r\n\
             {cors_headers}\r\n",
            payload.len()
        );
        let total_bytes =
            header
                .len()
                .saturating_add(if method == "GET" { payload.len() } else { 0 });
        let deadline = Instant::now() + response_duration(total_bytes);
        write_all_before(stream, header.as_bytes(), stop_flag, deadline)?;
        if method == "GET" {
            for part in payload.chunks(64 * 1024) {
                write_all_before(stream, part, stop_flag, deadline)?;
            }
        }
        return Ok(());
    }

    let body = b"Not Found";
    let resp = format!(
        "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n{cors_headers}\r\n",
        body.len()
    );
    let deadline = Instant::now() + response_duration(resp.len() + body.len());
    write_all_before(stream, resp.as_bytes(), stop_flag, deadline)?;
    if method != "HEAD" {
        write_all_before(stream, body, stop_flag, deadline)?;
    }
    Ok(())
}

fn encode_token(token: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in token {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn single_query_value<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    let mut found = None;
    for part in query.split('&') {
        if let Some((key, value)) = part.split_once('=')
            && key == name
        {
            if found.is_some() {
                return None;
            }
            found = Some(value);
        }
    }
    found
}

fn token_matches(expected: &[u8; 32], provided: &str) -> bool {
    let bytes = provided.as_bytes();
    if bytes.len() != 64 {
        return false;
    }
    let decode = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut diff = 0u8;
    for (i, expected_byte) in expected.iter().enumerate() {
        let hi = decode(bytes[i * 2]);
        let lo = decode(bytes[i * 2 + 1]);
        let (Some(hi), Some(lo)) = (hi, lo) else {
            return false;
        };
        diff |= (hi << 4 | lo) ^ expected_byte;
    }
    diff == 0
}

fn write_simple_response(
    stream: &mut std::net::TcpStream,
    stop_flag: &AtomicBool,
    status: &[u8],
    body: &[u8],
    extra_headers: &str,
    include_body: bool,
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
        String::from_utf8_lossy(status),
        body.len(),
        extra_headers
    );
    let deadline = Instant::now() + response_duration(header.len() + body.len());
    write_all_before(stream, header.as_bytes(), stop_flag, deadline)?;
    if include_body {
        write_all_before(stream, body, stop_flag, deadline)?;
    }
    Ok(())
}

fn parse_request_headers(head: &str) -> Option<Vec<(&str, &str)>> {
    fn is_tchar(byte: u8) -> bool {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    }

    let mut headers = Vec::with_capacity(16);
    for line in head.lines().skip(1) {
        if line.is_empty() || line.starts_with([' ', '\t']) {
            return None;
        }
        let (name, value) = line.split_once(':')?;
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return None;
        }
        let value = value.trim_matches([' ', '\t']);
        if value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            return None;
        }
        headers.push((name, value));
    }
    Some(headers)
}

fn header_values<'a>(headers: &[(&'a str, &'a str)], wanted: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter_map(|&(name, value)| name.eq_ignore_ascii_case(wanted).then_some(value))
        .collect()
}

fn host_allowed(host: &str, port: u16) -> bool {
    let port = port.to_string();
    [
        "127.0.0.1".to_string(),
        format!("127.0.0.1:{port}"),
        "localhost".to_string(),
        format!("localhost:{port}"),
    ]
    .iter()
    .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

/// Launches an `http://` or `https://` URL in the user's default system web browser.
/// Rejects non-HTTP schemes and shell metacharacters to prevent OS command injection.
pub fn open_url_in_browser(url: &str) -> Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(SwdScopeError::Trace(
            "Only http:// and https:// URLs may be opened in browser".into(),
        ));
    }
    if url.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '"' | '\'' | '`' | '$' | ';' | '&' | '|' | '<' | '>' | '^' | '%' | '\n' | '\r'
            )
    }) {
        return Err(SwdScopeError::Trace(
            "Refusing to open URL containing unsafe shell characters".into(),
        ));
    }

    // Spawn and return immediately. Some desktop xdg-open implementations stay
    // attached to the browser process until it exits; waiting here would freeze
    // the UI thread even though the bridge is already serving the trace.
    let mut command = {
        #[cfg(target_os = "macos")]
        {
            let mut c = std::process::Command::new("open");
            c.arg(url);
            c
        }
        #[cfg(target_os = "linux")]
        {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(url);
            c
        }
        #[cfg(target_os = "windows")]
        {
            let mut c = std::process::Command::new("rundll32");
            c.args(["url.dll,FileProtocolHandler", url]);
            c
        }
    };
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| SwdScopeError::Trace(format!("failed to launch browser: {e}")))?;
    // We deliberately do not retain/wait on the launcher. Dropping Child does not
    // kill the process; it merely releases the handle, which is what a browser
    // hand-off needs. If the launcher fails asynchronously the bridge URL remains
    // available for manual opening and is still shown in the UI toast.
    drop(child);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perfetto::encode_pftrace;
    use swdscope_core::{TraceEvent, TraceEventKind};

    fn raw_request(payload: &[u8], request: &[u8]) -> Vec<u8> {
        let bridge = PerfettoHttpBridge::start(payload.to_vec(), 0).unwrap();
        raw_request_authenticated(&bridge, request)
    }

    fn raw_request_authenticated(bridge: &PerfettoHttpBridge, request: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(request);
        let authorized = text.replace(
            "/trace.pftrace HTTP/1.1",
            &format!("{} HTTP/1.1", bridge.authorized_path()),
        );
        exchange_raw(bridge, authorized.as_bytes())
    }

    fn exchange_raw(bridge: &PerfettoHttpBridge, request: &[u8]) -> Vec<u8> {
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", bridge.port())).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.write_all(request).unwrap();
        let mut response = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match conn.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => response.extend_from_slice(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("reading HTTP response failed: {e}"),
            }
        }
        response
    }

    #[test]
    fn http_bridge_serves_pftrace_with_perfetto_cors_headers() {
        let payload = encode_pftrace(&[TraceEvent {
            timestamp_ns: 1000,
            track_id: 1,
            track_name: "TaskA".into(),
            name: "Run".into(),
            kind: TraceEventKind::Instant,
            value: None,
        }]);
        let bridge = PerfettoHttpBridge::start(payload.clone(), 0).unwrap();
        assert!(
            bridge
                .perfetto_ui_url()
                .starts_with("https://ui.perfetto.dev/#!/?url=http://127.0.0.1:")
        );

        // Send raw HTTP GET to verify exact CORS headers and binary payload
        let resp = raw_request_authenticated(
            &bridge,
            b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );

        let split = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let headers = String::from_utf8_lossy(&resp[..split]);
        let body = &resp[split + 4..];

        assert!(headers.contains("HTTP/1.1 200 OK"));
        assert!(headers.contains("Access-Control-Allow-Origin: https://ui.perfetto.dev"));
        assert_eq!(body, payload.as_slice());
    }

    #[test]
    fn http_bridge_requires_per_session_capability_token() {
        let payload = b"secret-trace-bytes";
        let bridge = PerfettoHttpBridge::start(payload.to_vec(), 0).unwrap();
        let url = bridge.trace_url();
        let token = url.split_once("?token=").unwrap().1;
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(
            bridge
                .perfetto_ui_url()
                .contains(&format!("?token={token}"))
        );

        let duplicate = format!(
            "GET /trace.pftrace?token={token}&token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        );
        for request in [
            b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".as_slice(),
            b"GET /trace.pftrace?token=0000000000000000000000000000000000000000000000000000000000000000 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".as_slice(),
            duplicate.as_bytes(),
        ] {
            let response = exchange_raw(&bridge, request);
            assert!(
                response.starts_with(b"HTTP/1.1 401 Unauthorized"),
                "unexpected response: {}",
                String::from_utf8_lossy(&response[..response.len().min(120)])
            );
            assert!(!response.windows(payload.len()).any(|w| w == payload));
        }

        let head = format!(
            "HEAD {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            bridge.authorized_path()
        );
        let response = exchange_raw(&bridge, head.as_bytes());
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
        assert!(response.ends_with(b"\r\n\r\n"));
        assert!(!response.windows(payload.len()).any(|w| w == payload));
    }

    #[test]
    fn idle_client_does_not_block_other_requests_or_bridge_shutdown() {
        let bridge = PerfettoHttpBridge::start(vec![7u8; 128 * 1024], 0).unwrap();
        let _idle = std::net::TcpStream::connect(("127.0.0.1", bridge.port())).unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let started = Instant::now();
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", bridge.port())).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            bridge.authorized_path()
        );
        conn.write_all(request.as_bytes()).unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).unwrap();
        assert!(resp.starts_with(b"HTTP/1.1 200 OK"));
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "idle peer delayed a healthy request for {:?}",
            started.elapsed()
        );

        let drop_started = Instant::now();
        drop(bridge);
        assert!(
            drop_started.elapsed() < Duration::from_millis(800),
            "bridge shutdown waited on an idle client for {:?}",
            drop_started.elapsed()
        );
    }

    #[test]
    fn http_bridge_rejects_rebinding_host_header() {
        let bridge = PerfettoHttpBridge::start(vec![1, 2, 3], 0).unwrap();
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", bridge.port())).unwrap();
        conn.write_all(b"GET /trace.pftrace HTTP/1.1\r\nHost: evil.attacker.example\r\n\r\n")
            .unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).unwrap();
        assert!(resp.starts_with(b"HTTP/1.1 403 Forbidden"));
        assert!(!resp.windows(3).any(|w| w == [1, 2, 3]));
    }

    #[test]
    fn open_url_rejects_non_http_and_shell_metacharacters() {
        assert!(open_url_in_browser("file:///etc/passwd").is_err());
        assert!(
            open_url_in_browser(
                "https://ui.perfetto.dev/#!/?url=http://127.0.0.1:9001/trace.pftrace&calc.exe"
            )
            .is_err()
        );
        assert!(open_url_in_browser("http://127.0.0.1:9001/trace.pftrace;rm -rf /").is_err());
    }

    #[test]
    fn duplicate_host_or_origin_headers_are_rejected() {
        let payload = b"unique-trace-payload";
        let duplicate_host =
            b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\nHost: evil.example\r\n\r\n";
        let response = raw_request(payload, duplicate_host);
        assert!(
            response.starts_with(b"HTTP/1.1 400 Bad Request"),
            "duplicate Host must be a bad request, got: {}",
            String::from_utf8_lossy(&response[..response.len().min(100)])
        );
        assert!(!response.windows(payload.len()).any(|w| w == payload));

        let duplicate_origin = b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://ui.perfetto.dev\r\nOrigin: https://evil.example\r\n\r\n";
        let response = raw_request(payload, duplicate_origin);
        assert!(
            response.starts_with(b"HTTP/1.1 400 Bad Request"),
            "duplicate Origin must be rejected even if the first value is allowed"
        );
        assert!(!response.windows(payload.len()).any(|w| w == payload));

        let bad_origin = b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n";
        let response = raw_request(payload, bad_origin);
        assert!(response.starts_with(b"HTTP/1.1 403 Forbidden"));
    }

    #[test]
    fn oversized_or_incomplete_request_is_not_answered_with_200() {
        let payload = b"unique-trace-payload";
        let bridge = PerfettoHttpBridge::start(payload.to_vec(), 0).unwrap();
        let prefix = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: ",
            bridge.authorized_path()
        );
        let suffix = "\r\n\r\n";
        let exact_len = MAX_HTTP_REQUEST_BYTES;
        let padding = "a".repeat(exact_len - prefix.len() - suffix.len());
        let exact = format!("{prefix}{padding}{suffix}");
        assert_eq!(exact.len(), exact_len);
        let response = raw_request_authenticated(&bridge, exact.as_bytes());
        assert!(
            response.starts_with(b"HTTP/1.1 200 OK"),
            "a request whose terminator ends exactly at the limit must be accepted"
        );

        let oversized = format!("{prefix}{padding}a{suffix}");
        let response = raw_request_authenticated(&bridge, oversized.as_bytes());
        assert!(
            response.starts_with(b"HTTP/1.1 431 Request Header Fields Too Large"),
            "oversized headers must not be parsed as a truncated valid request, got: {}",
            String::from_utf8_lossy(&response[..response.len().min(100)])
        );
        assert!(!response.windows(payload.len()).any(|w| w == payload));

        let mut conn = std::net::TcpStream::connect(("127.0.0.1", bridge.port())).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.write_all(b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .unwrap();
        conn.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = Vec::new();
        conn.read_to_end(&mut response).unwrap();
        assert!(
            response.starts_with(b"HTTP/1.1 400 Bad Request"),
            "headers without a terminating blank line must be rejected"
        );
        assert!(!response.windows(payload.len()).any(|w| w == payload));
    }

    #[test]
    fn malformed_header_lines_are_rejected() {
        let response = raw_request(
            b"payload",
            b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\nBad Header: value\r\n\r\n",
        );
        assert!(response.starts_with(b"HTTP/1.1 400 Bad Request"));
        let response = raw_request(
            b"payload",
            b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\n folded\r\n\r\n",
        );
        assert!(response.starts_with(b"HTTP/1.1 400 Bad Request"));
    }

    #[test]
    fn slow_client_pausing_after_headers_still_receives_complete_payload() {
        // Several MiB is much larger than loopback socket buffers, so the server
        // write blocks while the client pauses > 500 ms write timeout.
        let payload_len = 4 * 1024 * 1024 + 7_777;
        let payload: Vec<u8> = (0..payload_len)
            .map(|i| {
                let i = i as u32;
                (i.wrapping_mul(31).wrapping_add(17) & 0xff) as u8
            })
            .collect();
        let bridge = PerfettoHttpBridge::start(payload.clone(), 0).unwrap();

        let mut conn = std::net::TcpStream::connect(("127.0.0.1", bridge.port())).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            bridge.authorized_path()
        );
        conn.write_all(request.as_bytes()).unwrap();

        // Read only the response headers, then stop consuming the body.
        let mut header = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while !header.ends_with(b"\r\n\r\n") {
            let n = conn.read(&mut byte).expect("read response header byte");
            assert_eq!(n, 1, "connection closed before response headers completed");
            header.push(byte[0]);
            assert!(header.len() < 8 * 1024, "runaway response headers");
        }
        let header_str = String::from_utf8_lossy(&header);
        assert!(
            header_str.starts_with("HTTP/1.1 200 OK"),
            "header: {header_str}"
        );
        assert!(
            header_str.contains(&format!("Content-Length: {payload_len}")),
            "header: {header_str}"
        );
        assert!(
            header_str.contains("Access-Control-Allow-Origin: https://ui.perfetto.dev"),
            "header: {header_str}"
        );

        // Pause longer than the per-syscall 500 ms write timeout.
        thread::sleep(Duration::from_millis(800));

        let mut body = Vec::with_capacity(payload_len);
        conn.read_to_end(&mut body)
            .expect("read complete trace response body");
        assert_eq!(
            body.len(),
            payload.len(),
            "truncated 200 response after slow client pause"
        );
        assert!(body == payload, "response body bytes differ from payload");
    }
}
