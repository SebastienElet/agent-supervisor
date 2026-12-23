use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookError, WebhookRequest, WebhookSecret, WebhookTransport, WebhookUrl,
};

#[path = "../../../tests/support/mod.rs"]
mod support;
use support::write_executable;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-webhook-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone)]
struct RecordedHttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    raw_headers: String,
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct PlannedHttpResponse {
    status_line: String,
    extra_headers: Vec<String>,
    body: String,
    delay: Duration,
}

impl PlannedHttpResponse {
    fn status(code: u16, reason: &str, body: &str) -> Self {
        Self {
            status_line: format!("HTTP/1.1 {code} {reason}"),
            extra_headers: Vec::new(),
            body: body.to_owned(),
            delay: Duration::ZERO,
        }
    }
}

struct LocalWebhookServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalWebhookServer {
    fn start(planned: Vec<PlannedHttpResponse>) -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responses = Arc::new(Mutex::new(planned));
        let shutdown = Arc::new(AtomicBool::new(false));

        let req_store = Arc::clone(&requests);
        let resp_store = Arc::clone(&responses);
        let stop_flag = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_http_connection(stream, &req_store, &resp_store);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            addr,
            requests,
            shutdown,
            handle: Some(handle),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn requests(&self) -> Vec<RecordedHttpRequest> {
        self.requests
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl Drop for LocalWebhookServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_http_connection(
    mut stream: TcpStream,
    requests: &Arc<Mutex<Vec<RecordedHttpRequest>>>,
    responses: &Arc<Mutex<Vec<PlannedHttpResponse>>>,
) -> Result<(), Box<dyn Error>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            return Ok(());
        }
        if let Some(slice) = chunk.get(..count) {
            buffer.extend_from_slice(slice);
        }
        if let Some(pos) = find_header_terminator(&buffer) {
            break pos;
        }
    };

    let head_bytes = buffer.get(..header_end).ok_or("missing header slice")?;
    let head_text = String::from_utf8_lossy(head_bytes).into_owned();
    let mut lines = head_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut req_parts = request_line.split_whitespace();
    let method = req_parts.next().unwrap_or_default().to_owned();
    let target = req_parts.next().unwrap_or_default().to_owned();

    let mut headers = HashMap::new();
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let trimmed = value.trim().to_owned();
            if lower == "content-length" {
                content_length = trimmed.parse::<usize>().unwrap_or(0);
            }
            headers.insert(lower, trimmed);
        }
    }

    let body_start = header_end + 4;
    let mut body = buffer.get(body_start..).unwrap_or_default().to_vec();
    while body.len() < content_length {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        if let Some(slice) = chunk.get(..count) {
            body.extend_from_slice(slice);
        }
    }
    body.truncate(content_length);

    if let Ok(mut guard) = requests.lock() {
        guard.push(RecordedHttpRequest {
            method,
            target,
            headers,
            raw_headers: head_text,
            body,
        });
    }

    let response = responses
        .lock()
        .ok()
        .and_then(|mut guard| {
            if guard.is_empty() {
                None
            } else {
                Some(guard.remove(0))
            }
        })
        .unwrap_or_else(|| PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"));

    if !response.delay.is_zero() {
        thread::sleep(response.delay);
    }

    let mut wire = format!(
        "{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status_line,
        response.body.len()
    );
    for extra in &response.extra_headers {
        wire.push_str(extra);
        wire.push_str("\r\n");
    }
    wire.push_str("\r\n");
    wire.push_str(&response.body);
    let _ = stream.write_all(wire.as_bytes());
    let _ = stream.flush();
    Ok(())
}

fn find_header_terminator(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

#[test]
fn curl_sends_bearer_authorization_over_exact_json_bytes() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("curl-bearer")?;
    let binary = tmp.path().join("curl-probe");
    write_executable(
        &binary,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$0.args"
previous=
for arg in "$@"; do
    if [ "$previous" = --config ]; then
        printf '%s' "$arg" > "$0.config-path"
        cp -p "$arg" "$0.config"
        break
    fi
    previous=$arg
done
exec curl "$@"
"#,
    )?;
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let secret = WebhookSecret::parse("unit-test-\"quoted\"-key\\with\\backslashes")?;
    let body = "{\n  \"message\": \"Héllo, webhook!\"\n}\n"
        .as_bytes()
        .to_vec();
    let request = WebhookRequest {
        url: WebhookUrl::parse(server.url("/hook"))?,
        secret,
        body: body.clone(),
    };

    assert!(!format!("{request:?}").contains("unit-test-\"quoted\"-key\\with\\backslashes"));
    let response =
        CurlWebhookTransport::with_binary(&binary, Duration::from_secs(5))?.send(&request)?;
    assert!(response.is_accepted());
    let args = fs::read_to_string(binary.with_extension("args"))?;
    assert!(!args.contains("unit-test-\"quoted\"-key\\with\\backslashes"));
    assert!(!args.contains("Authorization"));
    assert!(!args.contains("X-Hub-Signature-256"));
    let config_path = fs::read_to_string(binary.with_extension("config-path"))?;
    assert!(!Path::new(&config_path).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(binary.with_extension("config"))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let received = requests.first().ok_or("expected one HTTP request")?;
    assert_eq!(received.method, "POST");
    assert_eq!(received.target, "/hook");
    assert_eq!(received.body, body);
    assert_eq!(
        received.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        received.headers.get("authorization").map(String::as_str),
        Some("Bearer unit-test-\"quoted\"-key\\with\\backslashes")
    );
    assert!(!received.headers.contains_key("x-hub-signature-256"));
    assert!(!received.headers.contains_key("x-supervisor-signature"));
    assert!(!received.headers.contains_key("x-supervisor-timestamp"));
    assert!(!received.headers.contains_key("x-supervisor-delivery-id"));
    for header in ["authorization", "content-type"] {
        assert_eq!(
            received
                .raw_headers
                .lines()
                .filter(|line| {
                    line.split_once(':')
                        .is_some_and(|(name, _)| name.eq_ignore_ascii_case(header))
                })
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn curl_failure_redacts_bearer_secret_and_removes_private_config() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("curl-bearer-error")?;
    let binary = tmp.path().join("curl-error");
    write_executable(
        &binary,
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    if [ "$1" = --config ]; then
        shift
        printf '%s' "$1" > "$0.config-path"
        cat "$1" >&2
        break
    fi
    shift
done
cat > /dev/null
exit 7
"#,
    )?;
    let secret_raw = "unit-test-transport-secret";
    let request = WebhookRequest {
        url: WebhookUrl::parse("http://127.0.0.1/hook")?,
        secret: WebhookSecret::parse(secret_raw)?,
        body: b"{}".to_vec(),
    };
    let transport = CurlWebhookTransport::with_binary(&binary, Duration::from_secs(5))?;
    let Err(WebhookError::Transport { exit_code, detail }) = transport.send(&request) else {
        return Err("expected curl transport error".into());
    };
    assert_eq!(exit_code, Some(7));
    assert!(!detail.contains(secret_raw));
    assert!(detail.contains("Bearer [REDACTED]"));
    let config_path = fs::read_to_string(binary.with_extension("config-path"))?;
    assert!(!Path::new(&config_path).exists());
    Ok(())
}
