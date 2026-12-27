#[path = "../../../tests/support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::run_pass;
use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, Comment, CommitSha, ConsumptionUnit, ErrorCode, ExternalId, Forge, NonEmptyText,
    PartialError, PartialErrorScope, PullRequest, PullRequestInput, PullRequestNumber,
    PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    Agent, CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, KIND_CI_FAILURE, KIND_PR_COMMENT, RunError, RunReport, RunStatus,
    WakeupBatch, WakeupDispatcher,
};
use agent_supervisor_runtime::webhook::{
    DEFAULT_SENT_ACK_TIMEOUT, EnvWebhookDispatcher, WebhookRecoveryError,
    reconcile_unacknowledged_sent,
};
use agent_supervisor_store::claims::{ClaimNumber, ClaimStore, Clock, ExecutionId, ManualClock};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HandledRecord, RunLockAcquisition,
    RunMode, StateStore,
};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WEBHOOK_SCHEMA_VERSION, WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV,
    WebhookConfig, WebhookError, WebhookHttpResponse, WebhookPayload, WebhookRequest,
    WebhookSecret, WebhookTransport, WebhookUrl, WebhookWakeupDispatcher, parse_http_status_code,
};

const HERDR_EMPTY_FIXTURE: &str =
    include_str!("../../../tests/fixtures/herdr/snapshot_no_agents.json");
const CODEX_USAGE_OK: &str = include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json");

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

    fn redirect(location: &str) -> Self {
        Self {
            status_line: "HTTP/1.1 302 Found".to_owned(),
            extra_headers: vec![format!("Location: {location}")],
            body: String::new(),
            delay: Duration::ZERO,
        }
    }

    const fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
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

struct StaticHerdr {
    snapshot: HerdrSnapshot,
}

impl StaticHerdr {
    fn ok() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            snapshot: parse_snapshot_str(HERDR_EMPTY_FIXTURE)?,
        })
    }
}

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }
}

struct StubCodexbar {
    usage: HashMap<Provider, Result<CommandOutput, RunnerError>>,
    guard: HashMap<(Provider, GuardWindow), Result<CommandOutput, RunnerError>>,
}

impl StubCodexbar {
    fn codex_eligible() -> Self {
        let mut usage = HashMap::new();
        usage.insert(
            Provider::Codex,
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_USAGE_OK.to_owned(),
                stderr: String::new(),
            }),
        );
        let mut guard = HashMap::new();
        guard.insert(
            (Provider::Codex, GuardWindow::Weekly),
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: CODEX_GUARD_OK.to_owned(),
                stderr: String::new(),
            }),
        );
        Self { usage, guard }
    }
}

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        self.usage
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        self.guard
            .get(&(provider, window))
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }
}

struct StubAdapter {
    result: AdapterResult,
}

impl StubAdapter {
    const fn ok(result: AdapterResult) -> Self {
        Self { result }
    }
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn ephemeral_test_key(label: &str) -> String {
    format!("unit-test-key-{label}-{}", std::process::id())
}

fn ci_run(
    id: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    at: &Timestamp,
) -> Result<CiRun, Box<dyn Error>> {
    Ok(CiRun::new(
        ExternalId::parse(id)?,
        NonEmptyText::parse("ci")?,
        attempt,
        status,
        conclusion,
        Some(at.clone()),
    )?)
}

fn comment(id: &str, author: &str, at: &Timestamp) -> Result<Comment, Box<dyn Error>> {
    Ok(Comment::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        at.clone(),
        at.clone(),
    )?)
}

fn pr_snapshot(
    at: &Timestamp,
    ci_runs: Vec<CiRun>,
    comments: Vec<Comment>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("acme/service")?,
        number: PullRequestNumber::new(42)?,
        title: NonEmptyText::parse("PR #42 Confidential Title")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(std::iter::repeat_n('a', 40).collect::<String>())?,
        author: ActorId::parse("seb")?,
        updated_at: at.clone(),
        ci_runs,
        reviews: Vec::new(),
        requested_reviewers: None,
        review_viewer: None,
        comments,
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            25,
            Some(4800),
            Some(5000),
            Some(ts("2026-12-31T23:59:59Z")?),
        )?,
        pull_requests: vec![pr],
        tickets: Vec::new(),
        partial_errors,
    })?)
}

fn dispatcher_for_server(
    url: &str,
    secret: &str,
    timeout: Duration,
) -> Result<
    scheduling::PlannedDispatcher<Box<WebhookWakeupDispatcher<CurlWebhookTransport>>>,
    Box<dyn Error>,
> {
    let config = WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?)
        .with_timeout(timeout)?;
    Ok(scheduling::PlannedDispatcher(Box::new(
        WebhookWakeupDispatcher::with_curl(config)?,
    )))
}

#[path = "webhook/http.rs"]
mod http;

#[path = "webhook/resend.rs"]
mod resend;

#[path = "webhook/payload.rs"]
mod payload;

#[path = "webhook/dispatch_meta.rs"]
mod dispatch_meta;
use http::{assert_single_decision_status, run_pr_pass};

#[path = "webhook/lifecycle.rs"]
mod lifecycle;

#[path = "webhook/retry_limits.rs"]
mod retry_limits;
