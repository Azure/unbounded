use super::*;
use crate::telemetry::primitives::health::Probe;

#[cfg(test)]
pub(crate) fn get(
    telemetry: &Telemetry,
    path: &str,
    admission_usable: bool,
    output: &mut dyn Write,
) -> std::result::Result<Response, std::fmt::Error> {
    let diagnostics = Diagnostics {
        membership: telemetry.membership.get().cloned(),
        hardware: telemetry.hardware.get().cloned(),
        config: telemetry.config.get().cloned(),
        failures: telemetry.failures.clone(),
        metrics: telemetry.metrics.clone(),
        health: telemetry.health.clone(),
        admission: None,
        admission_usable,
    };
    diagnostics.get(path, output)
}

/// Status and body format selected for one diagnostics response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Response {
    Text,
    Metrics,
    Json,
    NotFound,
    Unavailable,
}

/// Immutable telemetry sources for the blocking diagnostics server.
pub(crate) struct Diagnostics {
    pub(crate) membership: Option<Arc<MembershipSnapshot>>,
    pub(crate) hardware: Option<Arc<dyn Fn() -> HardwareJob + Send + Sync>>,
    pub(crate) config: Option<Arc<str>>,
    pub(crate) failures: crate::telemetry::Failures,
    pub(crate) metrics: crate::telemetry::Metrics,
    pub(crate) health: crate::telemetry::Health,
    pub(crate) admission: Option<flow_control::SharedQuotas<AdmissionPolicy>>,
    pub(crate) admission_usable: bool,
}

impl Diagnostics {
    fn admission_usable(&self) -> bool {
        self.admission_usable
            && self
                .admission
                .as_ref()
                .is_none_or(|admission| !admission.is_stopped())
    }

    fn get(
        &self,
        path: &str,
        mut output: &mut dyn Write,
    ) -> std::result::Result<Response, std::fmt::Error> {
        let now = self.failures.now();
        let ready = self.admission_usable() && self.health.ready_at(now);
        const LIVE_PROBE: Probe = Probe::new("ok\n", "not live\n");
        const READY_PROBE: Probe = Probe::new("ready\n", "not ready\n");
        let path = path.split('?').next().unwrap_or(path);
        let (response, body, event) = match path {
            "/healthz" => {
                let (usable, body) = LIVE_PROBE.response(self.health.live_at(now));
                (
                    if usable {
                        Response::Text
                    } else {
                        Response::Unavailable
                    },
                    body,
                    Event::DiagnosticHealth,
                )
            }
            "/readyz" => {
                let (usable, body) = READY_PROBE.response(ready);
                (
                    if usable {
                        Response::Text
                    } else {
                        Response::Unavailable
                    },
                    body,
                    Event::DiagnosticReady,
                )
            }
            "/metrics" => (Response::Metrics, "", Event::DiagnosticMetrics),
            "/debug/membership" => (Response::Text, "", Event::DiagnosticMetrics),
            "/debug/config" => match self.config.as_ref().filter(|json| !json.is_empty()) {
                Some(_) => (Response::Json, "", Event::DiagnosticMetrics),
                None => (
                    Response::Unavailable,
                    "unavailable\n",
                    Event::DiagnosticMetrics,
                ),
            },
            "/debug/failures" | "/debug/aead" | "/debug/decrypt-failures" | "/debug/terminal" => {
                (Response::Text, "", Event::DiagnosticFailures)
            }
            _ => return Ok(Response::NotFound),
        };
        self.metrics.record(event, 1);
        if path == "/metrics" {
            self.metrics.write_prometheus(&mut output)?;
            writeln!(
                output,
                "# TYPE racer_ready gauge\nracer_ready {}\n# TYPE racer_live gauge\nracer_live {}",
                u8::from(ready),
                u8::from(self.health.live_at(now))
            )?;
        } else if path == "/debug/membership" {
            match self.membership.as_ref().and_then(|read| read.get()) {
                Some(state) => state.write(&mut output)?,
                None => output.write_str("unavailable fully_applied=0\n")?,
            }
        } else if path == "/debug/config" {
            let json = self.config.as_ref().filter(|json| !json.is_empty());
            output.write_str(json.map_or(body, |json| json))?;
        } else if path == "/debug/aead" {
            self.failures.write_aead(&mut output)?;
        } else if path == "/debug/decrypt-failures" {
            self.failures.write_decrypt(&mut output)?;
        } else if path == "/debug/terminal" {
            self.failures.write_protected(&mut output)?;
        } else if path == "/debug/failures" {
            self.failures.write(&mut output)?;
        } else {
            output.write_str(body)?;
        }
        Ok(response)
    }

    fn hardware(&self) -> std::result::Result<Vec<u8>, &'static str> {
        self.metrics.record(Event::DiagnosticHardware, 1);
        let prepare = self.hardware.as_ref().ok_or("unavailable")?;
        let job = prepare();
        let canceled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let walk = crate::hardware::Walk::new(canceled, crate::hardware::WORKING_BYTES);
        let report = match job(&walk) {
            Ok(report) => report,
            Err(crate::hardware::Abort::TooLarge) => return Err("response_too_large"),
            Err(crate::hardware::Abort::Canceled) => return Err("unavailable"),
        };
        let mut writer = Bounded::new(HARDWARE_BODY_BYTES);
        let result = serde_json::to_writer_pretty(&mut writer, &report)
            .map_err(|_| ())
            .and_then(|()| std::io::Write::write_all(&mut writer, b"\n").map_err(|_| ()));
        match result {
            Ok(()) => Ok(writer.buffer),
            Err(()) if writer.exceeded => Err("response_too_large"),
            Err(()) => Err("unavailable"),
        }
    }
}

/// The connection the diagnostics thread is serving, so shutdown can wake a
/// blocked read or write instead of waiting for its I/O timeout.
type ActiveConnection = Arc<Mutex<Option<std::net::TcpStream>>>;

/// Handle for the blocking diagnostics thread. Dropping it requests shutdown
/// and wakes the accept poll; the thread exits after its current connection.
pub(crate) struct RunningDiagnostics {
    #[cfg(test)]
    address: std::net::SocketAddr,
    stop: Arc<std::sync::atomic::AtomicBool>,
    active: ActiveConnection,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningDiagnostics {
    pub(crate) fn start(diagnostics: Diagnostics, address: std::net::SocketAddr) -> Result<Self> {
        let listener = std::net::TcpListener::bind(address).map_err(|_| Error::Unavailable)?;
        listener
            .set_nonblocking(true)
            .map_err(|_| Error::Unavailable)?;
        #[cfg(test)]
        let address = listener.local_addr().map_err(|_| Error::Unavailable)?;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let active = ActiveConnection::default();
        let thread_stop = stop.clone();
        let thread_active = active.clone();
        let handle = std::thread::Builder::new()
            .name("racer-diagnostics".into())
            .spawn(move || serve(listener, diagnostics, thread_stop, thread_active))
            .map_err(|_| Error::Unavailable)?;
        Ok(Self {
            #[cfg(test)]
            address,
            stop,
            active,
            thread: Some(handle),
        })
    }

    /// Stop the listener and wait up to `timeout` for its thread to exit.
    /// Returns whether the thread was joined.
    ///
    /// The accept poll is woken directly, and the active connection is shut
    /// down so an idle or slow client cannot hold the thread until its I/O
    /// timeout. If the thread still outlasts `timeout`, it is detached so
    /// process teardown cannot hang on it.
    pub(crate) fn shutdown(mut self, timeout: Duration) -> bool {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(stream) = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let Some(thread) = self.thread.take() else {
            return true;
        };
        thread.thread().unpark();
        let deadline = Instant::now() + timeout;
        while !thread.is_finished() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(1)));
        }
        thread.join().is_ok()
    }

    #[cfg(test)]
    pub(crate) fn local_addr(&self) -> std::net::SocketAddr {
        self.address
    }

    #[cfg(test)]
    fn has_active_connection(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }
}

impl Drop for RunningDiagnostics {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(stream) = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

/// Request heads are small: a method, an origin-form target, and a handful of
/// headers. Larger input is refused without buffering it.
const MAX_REQUEST_HEAD: usize = 16 * 1024;
/// Total budget for receiving a request head, and per-syscall budget for
/// writing a response. A peer that trickles bytes cannot hold the thread.
const CONNECTION_IO_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn serve(
    listener: std::net::TcpListener,
    diagnostics: Diagnostics,
    stop: Arc<std::sync::atomic::AtomicBool>,
    active: ActiveConnection,
) {
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = serve_connection(stream, &diagnostics, &stop, &active);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::park_timeout(ACCEPT_POLL_INTERVAL);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                diagnostics.metrics.record(Event::DiagnosticIoError, 1);
                break;
            }
        }
    }
}

/// Clears the active connection slot when the connection finishes.
struct ActiveConnectionGuard<'a>(&'a Mutex<Option<std::net::TcpStream>>);

impl Drop for ActiveConnectionGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

fn serve_connection(
    mut stream: std::net::TcpStream,
    diagnostics: &Diagnostics,
    stop: &std::sync::atomic::AtomicBool,
    active: &ActiveConnection,
) -> std::io::Result<()> {
    use std::io::Read as _;
    stream.set_read_timeout(Some(CONNECTION_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECTION_IO_TIMEOUT))?;
    let registered = stream.try_clone()?;
    *active.lock().unwrap_or_else(|error| error.into_inner()) = Some(registered);
    let _active = ActiveConnectionGuard(active);
    // Shutdown may have run between accepting and registering the stream.
    if stop.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + CONNECTION_IO_TIMEOUT;
    let mut buffered = Vec::with_capacity(1024);
    let (method, url) = loop {
        match parse_head(&buffered) {
            Head::Complete { method, target } => break (method, target),
            Head::Invalid => {
                return write_response(
                    &mut stream,
                    400,
                    "text/plain; charset=utf-8",
                    b"bad request\n",
                    false,
                );
            }
            Head::Incomplete if buffered.len() >= MAX_REQUEST_HEAD => {
                return write_response(
                    &mut stream,
                    400,
                    "text/plain; charset=utf-8",
                    b"bad request\n",
                    false,
                );
            }
            Head::Incomplete => {}
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        stream.set_read_timeout(Some(remaining))?;
        let mut chunk = [0; 2048];
        let remaining = MAX_REQUEST_HEAD - buffered.len();
        let want = remaining.min(chunk.len());
        let read = stream.read(&mut chunk[..want])?;
        if read == 0 {
            return Ok(());
        }
        buffered.extend_from_slice(&chunk[..read]);
    };
    let (status, content_type, body, allow_get) = response_parts(&method, &url, diagnostics);
    write_response(&mut stream, status, content_type, &body, allow_get)
}

enum Head {
    Complete { method: String, target: String },
    Incomplete,
    Invalid,
}

fn parse_head(buffered: &[u8]) -> Head {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(buffered) {
        Ok(httparse::Status::Complete(_)) => match (request.method, request.path) {
            (Some(method), Some(target)) => Head::Complete {
                method: method.to_owned(),
                target: target.to_owned(),
            },
            _ => Head::Invalid,
        },
        Ok(httparse::Status::Partial) => Head::Incomplete,
        Err(_) => Head::Invalid,
    }
}

fn response_parts(
    method: &str,
    url: &str,
    diagnostics: &Diagnostics,
) -> (u16, &'static str, Vec<u8>, bool) {
    if method != "GET" {
        return (
            405,
            "text/plain; charset=utf-8",
            b"method not allowed\n".to_vec(),
            true,
        );
    }
    let route = url.split('?').next().unwrap_or(url);
    let mut body = String::new();
    let result = if route == "/debug/hardware" {
        match diagnostics.hardware() {
            Ok(bytes) => Ok((Response::Json, bytes)),
            Err(message) => {
                body.push_str(message);
                body.push('\n');
                Ok((Response::Unavailable, body.into_bytes()))
            }
        }
    } else {
        diagnostics
            .get(url, &mut body)
            .map(|response| (response, body.into_bytes()))
    };
    let (response, body) = match result {
        Ok(result) => result,
        Err(_) => (Response::Unavailable, b"response too large\n".to_vec()),
    };
    let (status, content_type) = match response {
        Response::Text => (200, "text/plain; charset=utf-8"),
        Response::Metrics => (200, "text/plain; version=0.0.4; charset=utf-8"),
        Response::Json => (200, "application/json"),
        Response::NotFound => (404, "text/plain; charset=utf-8"),
        Response::Unavailable => (503, "text/plain; charset=utf-8"),
    };
    let body = if response == Response::NotFound {
        b"not found\n".to_vec()
    } else {
        body
    };
    (status, content_type, body, false)
}

fn write_response(
    stream: &mut std::net::TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    allow_get: bool,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Unknown",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if allow_get {
        head.push_str("Allow: GET\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// Why a hardware report could not be encoded.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum Encode {
    TooLarge,
    Failed,
}

/// Encode a hardware report as pretty JSON with a trailing newline.
#[cfg(test)]
fn encode_report(
    report: &crate::hardware::Report,
    limit: usize,
) -> std::result::Result<String, Encode> {
    let mut writer = Bounded::new(limit);
    let result = serde_json::to_writer_pretty(&mut writer, report)
        .map_err(|_| ())
        .and_then(|()| std::io::Write::write_all(&mut writer, b"\n").map_err(|_| ()));
    match result {
        Ok(()) => String::from_utf8(writer.buffer).map_err(|_| Encode::Failed),
        Err(()) if writer.exceeded => Err(Encode::TooLarge),
        Err(()) => Err(Encode::Failed),
    }
}

/// `io::Write` sink that refuses to grow past a fixed byte limit.
struct Bounded {
    buffer: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Bounded {
    fn new(limit: usize) -> Self {
        Self {
            buffer: Vec::with_capacity(limit),
            limit,
            exceeded: false,
        }
    }
}

impl std::io::Write for Bounded {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() > self.limit - self.buffer.len() {
            self.exceeded = true;
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.buffer.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::io::Write as _;
    use std::net::TcpStream;

    fn diagnostics() -> Diagnostics {
        Telemetry::default().diagnostics(
            flow_control::Quotas::new(AdmissionPolicy::new(crate::config::Limits::default()))
                .shared(),
        )
    }

    fn get(path: &str) -> String {
        let diagnostics = diagnostics();
        let mut body = String::new();
        diagnostics.get(path, &mut body).unwrap();
        body
    }

    #[test]
    fn health_and_failure_routes_are_served_without_a_worker() {
        assert_eq!(get("/healthz"), "ok\n");
        assert_eq!(get("/readyz"), "not ready\n");
        assert!(get("/metrics").contains("racer_requests_total"));
        assert!(get("/debug/failures").contains("total=0"));
        assert!(get("/debug/aead").contains("total=0"));
        assert_eq!(get("/debug/membership"), "unavailable fully_applied=0\n");
        assert_eq!(get("/debug/config"), "unavailable\n");
        let mut body = String::new();
        assert_eq!(
            diagnostics().get("/missing", &mut body).unwrap(),
            Response::NotFound
        );
    }

    #[test]
    fn bounded_writer_accepts_exact_limit_and_rejects_one_more() {
        let mut writer = Bounded::new(4);
        assert!(writer.write_all(b"abcd").is_ok());
        assert_eq!(writer.buffer, b"abcd");
        assert!(!writer.exceeded);
        assert!(writer.write_all(b"e").is_err());
        assert!(writer.exceeded);
        assert_eq!(writer.buffer, b"abcd");
        let mut writer = Bounded::new(4);
        assert!(writer.write_all(b"abcde").is_err());
        assert!(writer.exceeded);
        assert!(writer.buffer.is_empty());
        assert_eq!(writer.buffer.capacity(), 4);
    }

    #[test]
    fn encode_report_matches_pretty_json_and_enforces_limit() {
        let report = crate::hardware::Report {
            errors: vec!["x".into()],
            ..Default::default()
        };
        let expected = serde_json::to_string_pretty(&report).unwrap() + "\n";
        assert_eq!(
            encode_report(&report, expected.len()).as_deref(),
            Ok(expected.as_str())
        );
        assert_eq!(
            encode_report(&report, expected.len() - 1),
            Err(Encode::TooLarge)
        );
        assert_eq!(encode_report(&report, 0), Err(Encode::TooLarge));
    }

    #[test]
    fn blocking_server_binds_and_answers_health() {
        let running = RunningDiagnostics::start(diagnostics(), "127.0.0.1:0".parse().unwrap())
            .expect("bind diagnostics");
        let mut stream = TcpStream::connect(running.local_addr()).unwrap();
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("ok\n"), "{response}");
    }

    #[test]
    fn shutdown_joins_promptly_with_an_idle_client() {
        let running = RunningDiagnostics::start(diagnostics(), "127.0.0.1:0".parse().unwrap())
            .expect("bind diagnostics");
        let _idle = TcpStream::connect(running.local_addr()).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while !running.has_active_connection() {
            assert!(
                Instant::now() < until,
                "diagnostics did not accept the idle client"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        assert!(running.shutdown(Duration::from_secs(5)));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "shutdown took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn every_route_has_its_status_type_and_method_rule() {
        let running = RunningDiagnostics::start(diagnostics(), "127.0.0.1:0".parse().unwrap())
            .expect("bind diagnostics");
        let request = |head: &str| {
            let mut stream = TcpStream::connect(running.local_addr()).unwrap();
            stream.write_all(head.as_bytes()).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        };
        let get = |path: &str| request(&format!("GET {path} HTTP/1.1\r\nHost: local\r\n\r\n"));
        for path in [
            "/debug/failures",
            "/debug/aead",
            "/debug/terminal",
            "/debug/decrypt-failures",
            "/debug/membership",
        ] {
            let response = get(path);
            assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
            assert!(response.contains("Content-Type: text/plain"), "{path}");
        }
        let metrics = get("/metrics?x=1");
        assert!(metrics.contains("version=0.0.4"), "{metrics}");
        assert!(metrics.contains("racer_ready 0"), "{metrics}");
        assert!(get("/readyz").starts_with("HTTP/1.1 503"));
        assert!(get("/debug/config").starts_with("HTTP/1.1 503"));
        assert!(get("/debug/hardware").starts_with("HTTP/1.1 503"));
        for path in ["/debug/pprof", "/debug/gate-events", "/missing"] {
            assert!(get(path).starts_with("HTTP/1.1 404"), "{path}");
        }
        let post = request("POST /metrics HTTP/1.1\r\nHost: local\r\nContent-Length: 0\r\n\r\n");
        assert!(post.starts_with("HTTP/1.1 405"), "{post}");
        assert!(post.contains("Allow: GET\r\n"), "{post}");
        assert!(request("not http\r\n\r\n").starts_with("HTTP/1.1 400"));
    }

    #[test]
    fn request_head_size_is_bounded() {
        let running = RunningDiagnostics::start(diagnostics(), "127.0.0.1:0".parse().unwrap())
            .expect("bind diagnostics");
        let head = |length: usize| {
            let prefix = "GET /healthz?";
            let suffix = " HTTP/1.1\r\nHost: local\r\n\r\n";
            format!(
                "{prefix}{}{suffix}",
                "a".repeat(length - prefix.len() - suffix.len())
            )
        };
        let mut stream = TcpStream::connect(running.local_addr()).unwrap();
        stream.write_all(head(MAX_REQUEST_HEAD).as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");

        let mut stream = TcpStream::connect(running.local_addr()).unwrap();
        let _ = stream.write_all(head(MAX_REQUEST_HEAD + 1).as_bytes());
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    }
}
