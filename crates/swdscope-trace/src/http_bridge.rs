use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use swdscope_core::{Result, SwdScopeError};

/// Default local HTTP port expected by `ui.perfetto.dev` deep links.
pub const DEFAULT_PERFETTO_PORT: u16 = 9001;

/// Lightweight local HTTP CORS server hosting `/trace.pftrace` so `https://ui.perfetto.dev`
/// can fetch and render SwdScope traces with one click (zero manual upload!).
pub struct PerfettoHttpBridge {
    port: u16,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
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
        let stop_worker = Arc::clone(&stop_flag);
        let payload = Arc::new(pftrace_bytes);

        let worker = thread::Builder::new()
            .name("swdscope-perfetto-http".into())
            .spawn(move || {
                while !stop_worker.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let _ = handle_http_connection(&mut stream, &payload);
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
            stop_flag,
            worker: Some(worker),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn trace_url(&self) -> String {
        format!("http://127.0.0.1:{}/trace.pftrace", self.port)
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
    }
}

fn handle_http_connection(stream: &mut std::net::TcpStream, payload: &[u8]) -> std::io::Result<()> {
    // A single read() may only return the first line of the request; keep reading until
    // the header terminator (bounded) so browsers/Perfetto clients always get a response.
    const MAX_HTTP_REQUEST_BYTES: usize = 8 * 1024;
    let mut req_buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    while req_buf.len() < MAX_HTTP_REQUEST_BYTES {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        req_buf.extend_from_slice(&chunk[..n]);
        if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.windows(2).any(|w| w == b"\n\n")
        {
            break;
        }
    }
    if req_buf.is_empty() {
        return Ok(());
    }
    let req_str = String::from_utf8_lossy(&req_buf);
    let first_line = req_str.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let cors_headers = "Access-Control-Allow-Origin: https://ui.perfetto.dev\r\n\
                        Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
                        Access-Control-Allow-Headers: *\r\n\
                        Access-Control-Allow-Private-Network: true\r\n\
                        Cache-Control: no-cache\r\n\
                        Connection: close\r\n";

    if method == "OPTIONS" {
        let resp = format!("HTTP/1.1 204 No Content\r\n{cors_headers}\r\n");
        stream.write_all(resp.as_bytes())?;
        return stream.flush();
    }

    if (method == "GET" || method == "HEAD") && (path == "/trace.pftrace" || path == "/") {
        let header = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: application/octet-stream\r\n\
             Content-Length: {}\r\n\
             {cors_headers}\r\n",
            payload.len()
        );
        stream.write_all(header.as_bytes())?;
        if method == "GET" {
            stream.write_all(payload)?;
        }
        return stream.flush();
    }

    let body = b"Not Found";
    let resp = format!(
        "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n{cors_headers}\r\n",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    if method != "HEAD" {
        stream.write_all(body)?;
    }
    stream.flush()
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

    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("open").arg(url).status();

    #[cfg(target_os = "linux")]
    let status = std::process::Command::new("xdg-open").arg(url).status();

    #[cfg(target_os = "windows")]
    let status = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .status();

    let exit =
        status.map_err(|e| SwdScopeError::Trace(format!("failed to launch browser: {e}")))?;
    if !exit.success() {
        return Err(SwdScopeError::Trace(format!(
            "browser launcher exited with status {exit}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perfetto::encode_pftrace;
    use swdscope_core::{TraceEvent, TraceEventKind};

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
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", bridge.port())).unwrap();
        conn.write_all(b"GET /trace.pftrace HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).unwrap();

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
}
