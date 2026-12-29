use std::{
    collections::HashMap,
    error::Error,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Debug, Clone)]
pub(crate) struct RecordedHttpRequest {
    pub method: String,
    pub target: String,
    pub headers: HashMap<String, String>,
    pub raw_headers: String,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedHttpResponse {
    pub status_line: String,
    pub extra_headers: Vec<String>,
    pub body: String,
    pub delay: Duration,
}

impl PlannedHttpResponse {
    pub(crate) fn status(code: u16, reason: &str, body: &str) -> Self {
        Self {
            status_line: format!("HTTP/1.1 {code} {reason}"),
            extra_headers: Vec::new(),
            body: body.to_owned(),
            delay: Duration::ZERO,
        }
    }

    pub(crate) fn redirect(location: &str) -> Self {
        Self {
            status_line: "HTTP/1.1 302 Found".to_owned(),
            extra_headers: vec![format!("Location: {location}")],
            body: String::new(),
            delay: Duration::ZERO,
        }
    }

    pub(crate) const fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

pub(crate) struct LocalWebhookServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalWebhookServer {
    pub(crate) fn start(planned: Vec<PlannedHttpResponse>) -> Result<Self, Box<dyn Error>> {
        Self::start_with_default(
            planned,
            PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
        )
    }

    pub(crate) fn start_static(status_line: &str, body: &str) -> Result<Self, Box<dyn Error>> {
        Self::start_with_default(
            Vec::new(),
            PlannedHttpResponse {
                status_line: status_line.to_owned(),
                extra_headers: Vec::new(),
                body: body.to_owned(),
                delay: Duration::ZERO,
            },
        )
    }

    fn start_with_default(
        planned: Vec<PlannedHttpResponse>,
        default_response: PlannedHttpResponse,
    ) -> Result<Self, Box<dyn Error>> {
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
                        let _ = handle_http_connection(
                            stream,
                            &req_store,
                            &resp_store,
                            &default_response,
                        );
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

    pub(crate) fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub(crate) fn requests(&self) -> Vec<RecordedHttpRequest> {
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

type HttpHeadRead = Result<Option<(Vec<u8>, usize)>, Box<dyn Error>>;

fn read_http_head(stream: &mut TcpStream) -> HttpHeadRead {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(chunk.get(..count).unwrap_or_default());
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(Some((buffer, pos)));
        }
    }
}

fn parse_http_head(head_bytes: &[u8]) -> (String, String, HashMap<String, String>, String, usize) {
    let raw_headers = String::from_utf8_lossy(head_bytes).into_owned();
    let mut lines = raw_headers.split("\r\n");
    let mut req_parts = lines.next().unwrap_or_default().split_whitespace();
    let method = req_parts.next().unwrap_or_default().to_owned();
    let target = req_parts.next().unwrap_or_default().to_owned();

    let mut headers = HashMap::new();
    let mut content_length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        let trimmed = value.trim().to_owned();
        if lower == "content-length" {
            content_length = trimmed.parse::<usize>().unwrap_or(0);
        }
        headers.insert(lower, trimmed);
    }
    (method, target, headers, raw_headers, content_length)
}

fn read_http_body(
    stream: &mut TcpStream,
    initial: &[u8],
    content_length: usize,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut body = initial.to_vec();
    let mut chunk = [0_u8; 4096];
    while body.len() < content_length {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        body.extend_from_slice(chunk.get(..count).unwrap_or_default());
    }
    body.truncate(content_length);
    Ok(body)
}

fn next_response(
    responses: &Arc<Mutex<Vec<PlannedHttpResponse>>>,
    default_response: &PlannedHttpResponse,
) -> PlannedHttpResponse {
    responses
        .lock()
        .ok()
        .and_then(|mut guard| (!guard.is_empty()).then(|| guard.remove(0)))
        .unwrap_or_else(|| default_response.clone())
}

fn handle_http_connection(
    mut stream: TcpStream,
    requests: &Arc<Mutex<Vec<RecordedHttpRequest>>>,
    responses: &Arc<Mutex<Vec<PlannedHttpResponse>>>,
    default_response: &PlannedHttpResponse,
) -> Result<(), Box<dyn Error>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let Some((buffer, header_end)) = read_http_head(&mut stream)? else {
        return Ok(());
    };
    let head_bytes = buffer.get(..header_end).ok_or("missing header slice")?;
    let (method, target, headers, raw_headers, content_length) = parse_http_head(head_bytes);
    let body = read_http_body(
        &mut stream,
        buffer.get(header_end + 4..).unwrap_or_default(),
        content_length,
    )?;

    if let Ok(mut guard) = requests.lock() {
        guard.push(RecordedHttpRequest {
            method,
            target,
            headers,
            raw_headers,
            body,
        });
    }

    let response = next_response(responses, default_response);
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
