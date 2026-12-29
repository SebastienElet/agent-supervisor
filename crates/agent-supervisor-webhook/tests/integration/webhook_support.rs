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

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-webhook-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RecordedHttpRequest {
    pub method: String,
    pub target: String,
    pub headers: HashMap<String, String>,
    pub raw_headers: String,
    pub body: Vec<u8>,
}

pub(crate) struct LocalWebhookServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalWebhookServer {
    pub(crate) fn start(status_line: &str, body: &str) -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let wire_response = format!(
            "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        let recorded = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_once(stream, &recorded, &wire_response);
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

fn serve_once(
    mut stream: TcpStream,
    requests: &Mutex<Vec<RecordedHttpRequest>>,
    wire_response: &str,
) -> Result<(), Box<dyn Error>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let Some((raw_headers, remainder)) = read_header_block(&mut stream)? else {
        return Ok(());
    };
    let (method, target, headers) = parse_request_head(&raw_headers);
    let content_length = headers
        .get("content-length")
        .and_then(|val| val.parse::<usize>().ok())
        .unwrap_or(0);
    let body = read_exact_body(&mut stream, remainder, content_length)?;

    if let Ok(mut guard) = requests.lock() {
        guard.push(RecordedHttpRequest {
            method,
            target,
            headers,
            raw_headers,
            body,
        });
    }

    let _ = stream.write_all(wire_response.as_bytes());
    let _ = stream.flush();
    Ok(())
}

type HeaderBlock = Option<(String, Vec<u8>)>;

fn read_header_block(stream: &mut TcpStream) -> Result<HeaderBlock, Box<dyn Error>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            return Ok(None);
        }
        if let Some(slice) = chunk.get(..count) {
            buffer.extend_from_slice(slice);
        }
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            let head_slice = buffer.get(..end).ok_or("missing header slice")?;
            let head = String::from_utf8_lossy(head_slice).into_owned();
            let rest = buffer.get(end + 4..).unwrap_or_default().to_vec();
            return Ok(Some((head, rest)));
        }
    }
}

fn parse_request_head(raw_headers: &str) -> (String, String, HashMap<String, String>) {
    let mut lines = raw_headers.split("\r\n");
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    (method, target, headers)
}

fn read_exact_body(
    stream: &mut TcpStream,
    mut body: Vec<u8>,
    content_length: usize,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut chunk = [0_u8; 4096];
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
    Ok(body)
}
