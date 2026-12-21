#[path = "support/planning.rs"]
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

use agent_supervisor::{
    claims::{ClaimNumber, ClaimStore, Clock, ExecutionId, ManualClock},
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{Agent, CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
    run::{
        AdapterSource, HerdrSource, KIND_CI_FAILURE, KIND_PR_COMMENT, RunError, RunReport,
        RunStatus, WakeupBatch, WakeupDispatcher,
    },
    state::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
        CiStatus, Comment, CommitSha, ConsumptionUnit, ErrorCode, ExternalId, Forge, NonEmptyText,
        PartialError, PartialErrorScope, PullRequest, PullRequestInput, PullRequestNumber,
        PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
    },
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HandledRecord,
        RunLockAcquisition, RunMode, StateStore,
    },
    webhook::{
        CurlWebhookTransport, DEFAULT_SENT_ACK_TIMEOUT, EnvWebhookDispatcher,
        WEBHOOK_SCHEMA_VERSION, WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV, WebhookConfig, WebhookError,
        WebhookHttpResponse, WebhookPayload, WebhookRequest, WebhookSecret, WebhookTransport,
        WebhookUrl, WebhookWakeupDispatcher, parse_http_status_code, reconcile_unacknowledged_sent,
    },
};

const HERDR_EMPTY_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_no_agents.json");
const GITHUB_COMPLETE_FIXTURE: &str = include_str!("fixtures/github_graphql_complete.json");
const CODEX_USAGE_OK: &str = include_str!("fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("fixtures/codexbar/codex_guard_ok.json");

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
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(std::iter::repeat_n('a', 40).collect::<String>())?,
        author: ActorId::parse("seb")?,
        updated_at: at.clone(),
        ci_runs,
        reviews: Vec::new(),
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
) -> Result<WebhookWakeupDispatcher<CurlWebhookTransport>, Box<dyn Error>> {
    let config = WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?)
        .with_timeout(timeout)?;
    Ok(WebhookWakeupDispatcher::with_curl(config)?)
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

fn run_pr_pass(
    store: &StateStore,
    at: &Timestamp,
    ci_runs: Vec<CiRun>,
    comments: Vec<Comment>,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    let Ok(herdr) = StaticHerdr::ok() else {
        return Err(RunError::InvalidConfig {
            reason: "failed to parse herdr fixture",
        });
    };
    let Ok(snap) = pr_snapshot(at, ci_runs, comments, Vec::new()) else {
        return Err(RunError::InvalidConfig {
            reason: "failed to construct PR snapshot",
        });
    };
    run_pass(
        store,
        at.clone(),
        &herdr,
        &StubAdapter::ok(snap),
        &StubCodexbar::codex_eligible(),
        dispatcher,
    )
}

fn assert_valid_authenticated_request(
    req: &RecordedHttpRequest,
    expected_path: &str,
    expected_ts: &Timestamp,
    secret_raw: &str,
) -> Result<WebhookPayload, Box<dyn Error>> {
    assert_eq!(req.method, "POST");
    assert_eq!(req.target, expected_path);
    assert_eq!(
        req.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );

    assert_eq!(
        req.headers.get("authorization"),
        Some(&format!("Bearer {secret_raw}"))
    );
    assert!(!req.headers.contains_key("x-hub-signature-256"));

    let payload: WebhookPayload = serde_json::from_slice(&req.body)?;
    assert_eq!(payload.schema_version, WEBHOOK_SCHEMA_VERSION);
    assert_eq!(&payload.evaluated_at, expected_ts);
    Ok(payload)
}

#[test]
fn local_server_receives_authenticated_post_and_transitions_pending_to_sent_on_2xx_only()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("authenticated-post-2xx")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let secret_raw = ephemeral_test_key("local-2xx");

    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
        PlannedHttpResponse::status(202, "Accepted", "{\"queued\":true}"),
    ])?;
    let dispatcher = dispatcher_for_server(
        &server.url("/routines/personal"),
        &secret_raw,
        Duration::from_secs(5),
    )?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;
    assert!(server.requests().is_empty());

    let t1 = ts("2026-12-15T14:02:00Z")?;
    let c1 = comment("c-1", "alice", &t1)?;
    let pass1 = run_pr_pass(&store, &t1, Vec::new(), vec![c1.clone()], &dispatcher)?;
    assert_eq!(pass1.status, RunStatus::Evaluated);
    assert_eq!(pass1.counters.wakeups, 1);
    assert_eq!(pass1.sent_decisions.len(), 1);
    assert!(pass1.pending_decisions.is_empty());

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let req = requests.first().ok_or("expected one HTTP request")?;
    let payload = assert_valid_authenticated_request(req, "/routines/personal", &t1, &secret_raw)?;
    assert_eq!(payload.evaluated_at, t1);
    assert_eq!(payload.recommended_agent, Agent::Codex);
    assert_eq!(payload.decision_count, 1);
    let meta = payload.decisions.first().ok_or("expected decision meta")?;
    assert_eq!(meta.kind.as_str(), KIND_PR_COMMENT);
    assert_eq!(meta.event_count, 1);
    assert_eq!(meta.attempt, 1);

    let persisted = store.load_state()?.ok_or("expected persisted state")?;
    let decision = persisted.decisions().first().ok_or("expected decision")?;
    assert_eq!(decision.status(), DecisionStatus::Sent);
    assert_eq!(decision.id(), &meta.id);
    let observations: serde_json::Value = serde_json::from_slice(&fs::read(
        store.paths().state_dir().join("observations.json"),
    )?)?;
    assert_eq!(
        observations
            .pointer("/passes/1/webhook_delivery/status_code")
            .and_then(serde_json::Value::as_u64),
        Some(200)
    );
    assert_eq!(
        observations
            .pointer("/passes/1/webhook_delivery/delivery_id")
            .and_then(serde_json::Value::as_str),
        Some(payload.delivery_id.as_str())
    );

    let t2 = ts("2026-12-15T14:12:00Z")?;
    let c2 = comment("c-2", "bob", &t2)?;
    let pass2 = run_pr_pass(&store, &t2, Vec::new(), vec![c1, c2], &dispatcher)?;
    assert_eq!(pass2.counters.wakeups, 1);
    assert_eq!(pass2.sent_decisions.len(), 1);
    assert_eq!(server.requests().len(), 2);
    Ok(())
}

fn assert_single_decision_status(
    store: &StateStore,
    expected: DecisionStatus,
) -> Result<(), Box<dyn Error>> {
    let persisted = store.load_state()?.ok_or("expected state")?;
    assert_eq!(persisted.decisions().len(), 1);
    assert_eq!(
        persisted.decisions().first().map(DecisionRecord::status),
        Some(expected)
    );
    Ok(())
}

#[test]
fn non_2xx_redirect_network_error_and_timeout_keep_decision_pending() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("non-2xx-stays-pending")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let secret_raw = ephemeral_test_key("failures");

    let redirect_target =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(503, "Service Unavailable", "{\"error\":\"down\"}"),
        PlannedHttpResponse::status(401, "Unauthorized", "{\"error\":\"bad sig\"}"),
        PlannedHttpResponse::status(429, "Too Many Requests", "{}"),
        PlannedHttpResponse::redirect(&redirect_target.url("/should-not-follow")),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}")
            .with_delay(Duration::from_millis(600)),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
    ])?;

    let fast_timeout_dispatcher = dispatcher_for_server(
        &server.url("/hook"),
        &secret_raw,
        Duration::from_millis(250),
    )?;
    let normal_dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &normal_dispatcher)?;

    let c1 = comment("c-fail", "alice", &ts("2026-12-15T14:02:00Z")?)?;
    for (minute, expected_http) in [(2_u8, "503"), (4, "401"), (6, "429"), (8, "302")] {
        let now = ts(&format!("2026-12-15T14:{minute:02}:00Z"))?;
        let Err(err) = run_pr_pass(
            &store,
            &now,
            Vec::new(),
            vec![c1.clone()],
            &normal_dispatcher,
        ) else {
            return Err(format!("non-2xx HTTP {expected_http} must fail wakeup dispatch").into());
        };
        let msg = err.to_string();
        assert!(
            msg.contains(expected_http),
            "expected HTTP {expected_http} in `{msg}`"
        );
        assert!(!msg.contains(&secret_raw));
        assert_single_decision_status(&store, DecisionStatus::Pending)?;
        let observations: serde_json::Value = serde_json::from_slice(&fs::read(
            store.paths().state_dir().join("observations.json"),
        )?)?;
        let last = observations
            .get("passes")
            .and_then(serde_json::Value::as_array)
            .and_then(|passes| passes.last())
            .ok_or("last pass")?;
        assert_eq!(
            last.get("webhook_rejected_status")
                .and_then(serde_json::Value::as_u64),
            Some(expected_http.parse()?)
        );
    }
    assert!(
        redirect_target.requests().is_empty(),
        "302 redirect must never be followed"
    );

    let t_timeout = ts("2026-12-15T14:10:00Z")?;
    let Err(timeout_err) = run_pr_pass(
        &store,
        &t_timeout,
        Vec::new(),
        vec![c1.clone()],
        &fast_timeout_dispatcher,
    ) else {
        return Err("slow server must time out".into());
    };
    assert!(timeout_err.to_string().contains("timed out"));
    assert_single_decision_status(&store, DecisionStatus::Pending)?;

    relaunch_pending(&store, "2026-12-15T14:11:00Z")?;
    let closed_listener = TcpListener::bind("127.0.0.1:0")?;
    let closed_addr = closed_listener.local_addr()?;
    drop(closed_listener);
    let unreachable_dispatcher = dispatcher_for_server(
        &format!("http://{closed_addr}/hook"),
        &secret_raw,
        Duration::from_secs(2),
    )?;
    let t_net = ts("2026-12-15T14:12:00Z")?;
    let Err(net_err) = run_pr_pass(
        &store,
        &t_net,
        Vec::new(),
        vec![c1.clone()],
        &unreachable_dispatcher,
    ) else {
        return Err("unreachable endpoint must fail".into());
    };
    assert!(!net_err.to_string().contains(&secret_raw));
    assert_single_decision_status(&store, DecisionStatus::Pending)?;

    relaunch_pending(&store, "2026-12-15T14:13:00Z")?;
    let t_recover = ts("2026-12-15T14:14:00Z")?;
    let ok_report = run_pr_pass(&store, &t_recover, Vec::new(), vec![c1], &normal_dispatcher)?;
    assert_eq!(ok_report.counters.wakeups, 1);
    assert_eq!(ok_report.sent_decisions.len(), 1);
    assert_single_decision_status(&store, DecisionStatus::Sent)?;
    Ok(())
}

#[test]
fn sent_without_claim_or_handled_after_30_min_is_reevaluated_and_resent_only_if_justified()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sent-30m-recovery")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let secret_raw = ephemeral_test_key("recovery");

    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
    ])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pr_pass(
        &store,
        &t0,
        vec![ci_run("ci-1", 1, CiStatus::InProgress, None, &t0)?],
        Vec::new(),
        &dispatcher,
    )?;

    let t_sent = clock.advance(Duration::from_mins(2))?;
    let ci_fail = ci_run(
        "ci-1",
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        &t_sent,
    )?;
    let sent_pass = run_pr_pass(
        &store,
        &t_sent,
        vec![ci_fail.clone()],
        Vec::new(),
        &dispatcher,
    )?;
    assert_eq!(sent_pass.counters.wakeups, 1);
    assert_eq!(server.requests().len(), 1);
    let decision_id = sent_pass
        .sent_decisions
        .first()
        .ok_or("expected sent decision id")?
        .clone();

    let t_before = clock.advance(Duration::from_secs(29 * 60 + 59))?;
    let before_pass = run_pr_pass(
        &store,
        &t_before,
        vec![ci_fail.clone()],
        Vec::new(),
        &dispatcher,
    )?;
    assert_eq!(before_pass.counters.wakeups, 0);
    assert!(before_pass.pending_decisions.is_empty());
    assert_eq!(server.requests().len(), 1);

    let t_30m = clock.advance(Duration::from_secs(1))?;
    let resend_pass = run_pr_pass(
        &store,
        &t_30m,
        vec![ci_fail.clone()],
        Vec::new(),
        &dispatcher,
    )?;
    assert_eq!(resend_pass.counters.wakeups, 1);
    assert_eq!(resend_pass.sent_decisions, vec![decision_id.clone()]);
    assert_eq!(server.requests().len(), 2);

    let second_req = server
        .requests()
        .get(1)
        .cloned()
        .ok_or("expected second request")?;
    let second_payload: WebhookPayload = serde_json::from_slice(&second_req.body)?;
    let second_meta = second_payload
        .decisions
        .first()
        .ok_or("expected decision meta")?;
    assert_eq!(second_meta.id, decision_id);
    assert_eq!(second_meta.kind.as_str(), KIND_CI_FAILURE);
    assert_eq!(second_meta.attempt, 2);

    let t_60m = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let ci_fixed = ci_run(
        "ci-1",
        2,
        CiStatus::Completed,
        Some(CiConclusion::Success),
        &t_60m,
    )?;
    let obsolete_pass = run_pr_pass(
        &store,
        &t_60m,
        vec![ci_fail, ci_fixed],
        Vec::new(),
        &dispatcher,
    )?;
    assert!(obsolete_pass.obsoleted_decisions.contains(&decision_id));
    assert!(!obsolete_pass.sent_decisions.contains(&decision_id));
    let final_state = store.load_state()?.ok_or("expected state")?;
    assert!(
        final_state
            .historical_decision(&decision_id)
            .is_some_and(|d| d.status() == DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn sent_after_30_min_obsoletes_with_zero_resend_when_pr_event_resolved()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sent-30m-obsolete-zero-resend")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let secret_raw = ephemeral_test_key("obsolete");

    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(
        200,
        "OK",
        "{\"accepted\":true}",
    )])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pass(
        &store,
        t0.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t0, Vec::new(), Vec::new(), Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-temp", "alice", &t1)?;
    let sent = run_pass(
        &store,
        t1.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t1, Vec::new(), vec![c1], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(sent.counters.wakeups, 1);
    assert_eq!(server.requests().len(), 1);
    let decision_id = sent
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?
        .clone();

    let t2 = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let after_30m = run_pass(
        &store,
        t2.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t2, Vec::new(), Vec::new(), Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(after_30m.counters.wakeups, 0);
    assert_eq!(after_30m.obsoleted_decisions, vec![decision_id.clone()]);
    assert!(after_30m.sent_decisions.is_empty());
    assert!(after_30m.pending_decisions.is_empty());
    assert_eq!(server.requests().len(), 1);

    let persisted = store.load_state()?.ok_or("expected state")?;
    assert!(persisted.active_decision(&decision_id).is_none());
    assert_eq!(
        persisted
            .historical_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    Ok(())
}

#[test]
fn renewed_lease_expired_lease_and_handled_record_block_30_min_resend() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("lease-and-handled-protect")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let claims = ClaimStore::from_store(&store);
    let secret_raw = ephemeral_test_key("lease-protect");

    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(200, "OK", "{}"),
        PlannedHttpResponse::status(200, "OK", "{}"),
    ])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T10:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-long-run", "alice", &t1)?;
    let pass1 = run_pr_pass(&store, &t1, Vec::new(), vec![c1.clone()], &dispatcher)?;
    assert_eq!(pass1.counters.wakeups, 1);
    let decision_id = pass1
        .sent_decisions
        .first()
        .ok_or("expected sent decision")?
        .clone();

    let _ = clock.advance(Duration::from_mins(1))?;
    let exec_id = ExecutionId::parse("routine-run-1")?;
    let acq = claims.try_acquire(&decision_id, ClaimNumber::first(), &exec_id, &clock)?;
    let lease = match acq {
        agent_supervisor::claims::ClaimAcquisition::Acquired(lease) => lease,
        agent_supervisor::claims::ClaimAcquisition::AlreadyClaimed { .. }
        | agent_supervisor::claims::ClaimAcquisition::AlreadyHandled(_) => {
            return Err(format!("expected Acquired, got {acq:?}").into());
        }
    };

    let _ = clock.advance(Duration::from_mins(17))?;
    let _renewed = claims.renew_lease(&lease.token(), &clock)?;

    let t_past_30m = clock.advance(Duration::from_mins(15))?;
    let during_renewed = run_pr_pass(
        &store,
        &t_past_30m,
        Vec::new(),
        vec![c1.clone()],
        &dispatcher,
    )?;
    assert_eq!(during_renewed.counters.wakeups, 0);
    assert_eq!(server.requests().len(), 1);

    let t_after_lease_expiry = clock.advance(Duration::from_mins(10))?;
    let with_expired_lease = run_pr_pass(
        &store,
        &t_after_lease_expiry,
        Vec::new(),
        vec![c1.clone()],
        &dispatcher,
    )?;
    assert_eq!(with_expired_lease.counters.wakeups, 0);
    assert_eq!(server.requests().len(), 1);

    let handled = HandledRecord::new(
        decision_id.clone(),
        t_after_lease_expiry,
        Some(ClaimNumber::first().as_non_zero()),
        Some(NonEmptyText::parse("Completed by routine")?),
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected lock".into());
    };
    lock.write_handled_record(&handled)?;
    lock.release()?;

    let t_handled = clock.advance(Duration::from_mins(2))?;
    let after_handled = run_pr_pass(&store, &t_handled, Vec::new(), vec![c1], &dispatcher)?;
    assert_eq!(after_handled.counters.wakeups, 0);
    assert_eq!(server.requests().len(), 1);

    let state = store.load_state()?.ok_or("expected state")?;
    assert!(state.active_decision(&decision_id).is_none());
    assert_eq!(
        state
            .historical_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Handled)
    );
    Ok(())
}

#[test]
fn sent_after_30_min_defers_without_obsoleting_or_resending_on_degraded_scope()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("sent-30m-degraded")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let herdr = StaticHerdr::ok()?;
    let codexbar = StubCodexbar::codex_eligible();
    let secret_raw = ephemeral_test_key("degraded");

    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;
    let clock = ManualClock::new(ts("2026-12-15T14:00:00Z")?);

    let t0 = clock.now()?;
    let _ = run_pass(
        &store,
        t0.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t0, Vec::new(), Vec::new(), Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;

    let t1 = clock.advance(Duration::from_mins(2))?;
    let c1 = comment("c-deg", "alice", &t1)?;
    let _ = run_pass(
        &store,
        t1.clone(),
        &herdr,
        &StubAdapter::ok(pr_snapshot(&t1, Vec::new(), vec![c1], Vec::new())?),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(server.requests().len(), 1);

    let t2 = clock.advance(DEFAULT_SENT_ACK_TIMEOUT)?;
    let partial_err = PartialError::new(
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: RepositoryId::parse("acme/service")?,
            number: PullRequestNumber::new(42)?,
        },
        Some(ErrorCode::parse("graphql_partial")?),
        NonEmptyText::parse("Transient error")?,
    );
    let degraded_snapshot = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t2.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            25,
            Some(4800),
            Some(5000),
            Some(ts("2026-12-31T23:59:59Z")?),
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: vec![partial_err],
    })?;
    let degraded_pass = run_pass(
        &store,
        t2,
        &herdr,
        &StubAdapter::ok(degraded_snapshot),
        &codexbar,
        &dispatcher,
    )?;
    assert_eq!(degraded_pass.counters.wakeups, 0);
    assert_eq!(degraded_pass.counters.decisions_obsoleted, 0);
    assert_eq!(degraded_pass.counters.decisions_deferred, 1);
    assert_eq!(degraded_pass.pending_decisions.len(), 1);
    assert_eq!(server.requests().len(), 1);
    Ok(())
}

#[test]
fn corrupt_claim_or_handled_record_fails_closed_during_sent_reconciliation()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("corrupt-records")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    store.ensure_layout()?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let t_later = ts("2026-12-15T14:40:00Z")?;
    let event = comment("c-1", "alice", &t0)?.id().as_str().to_owned();
    let event_id: agent_supervisor::state::EventId =
        format!("github:acme/service#42:comment={event}").parse()?;
    let decision_id = DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?;
    let mut state = agent_supervisor::store::MachineState::empty(RunMode::Live, t0.clone());
    state.insert_pending_decision(DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![event_id],
        NonEmptyText::parse("Comment on PR")?,
        t0.clone(),
    )?)?;
    state.mark_decision_sent(&decision_id, t0)?;

    fs::write(store.paths().claim_path(&decision_id), "{not valid json")?;
    let mut state_corrupt_claim = state.clone();
    assert!(matches!(
        reconcile_unacknowledged_sent(
            &mut state_corrupt_claim,
            store.paths(),
            &t_later,
            DEFAULT_SENT_ACK_TIMEOUT,
        ),
        Err(WebhookError::Claim(_))
    ));
    assert_eq!(
        state_corrupt_claim
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    fs::remove_file(store.paths().claim_path(&decision_id))?;

    fs::write(store.paths().handled_path(&decision_id), "{not valid json")?;
    let mut state_corrupt_handled = state;
    assert!(matches!(
        reconcile_unacknowledged_sent(
            &mut state_corrupt_handled,
            store.paths(),
            &t_later,
            DEFAULT_SENT_ACK_TIMEOUT,
        ),
        Err(WebhookError::Store(_))
    ));
    assert_eq!(
        state_corrupt_handled
            .active_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    Ok(())
}

fn assert_minimal_payload_keys(
    body_text: &str,
    expected_id: &DecisionId,
) -> Result<(), Box<dyn Error>> {
    let json: serde_json::Value = serde_json::from_str(body_text)?;
    let root = json.as_object().ok_or("expected JSON object")?;
    let mut root_keys: Vec<&str> = root.keys().map(String::as_str).collect();
    root_keys.sort_unstable();
    assert_eq!(
        root_keys,
        vec![
            "decision_count",
            "decisions",
            "delivery_id",
            "evaluated_at",
            "recommended_agent",
            "schema_version",
        ]
    );

    let dec = root
        .get("decisions")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(serde_json::Value::as_object)
        .ok_or("expected first decision object")?;
    let mut dec_keys: Vec<&str> = dec.keys().map(String::as_str).collect();
    dec_keys.sort_unstable();
    assert_eq!(
        dec_keys,
        vec!["attempt", "created_at", "event_count", "id", "kind"]
    );
    assert_eq!(
        dec.get("id").and_then(serde_json::Value::as_str),
        Some(expected_id.as_str())
    );
    assert_eq!(
        dec.get("event_count").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        dec.get("attempt").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    Ok(())
}

#[test]
fn webhook_payload_contains_only_minimal_metadata_and_no_code_pro_data_or_secrets()
-> Result<(), Box<dyn Error>> {
    let secret_raw = ephemeral_test_key("minimal-meta");
    let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let dispatcher =
        dispatcher_for_server(&server.url("/hook"), &secret_raw, Duration::from_secs(5))?;

    let t0 = ts("2026-12-15T14:00:00Z")?;
    let pro_event: agent_supervisor::state::EventId =
        "bitbucket:acme-corp/confidential-payroll#99:comment=comment-secret-999".parse()?;
    let decision_id = DecisionId::parse("pr_comment-abcdef0123456789abcdef0123456789")?;
    let record = DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![pro_event],
        NonEmptyText::parse(
            "Fix Acme Corp confidential payroll formula in src/payroll.rs line 42",
        )?,
        t0.clone(),
    )?;

    let batch = WakeupBatch {
        evaluated_at: t0,
        route: agent_supervisor::route::RouteDecision {
            agent: Agent::Grok,
            provider: Some(Provider::Cursor),
            command: Some(vec![
                "cursor-agent".to_owned(),
                "--model".to_owned(),
                "grok-4.7".to_owned(),
            ]),
            evaluations: vec![agent_supervisor::route::CandidateEvaluation {
                agent: Agent::Codex,
                provider: Provider::Codex,
                status: agent_supervisor::route::CandidateStatus::Unavailable,
                reason: Some("codexbar stderr diagnostic secret-line".to_owned()),
                windows: Vec::new(),
                guard: None,
            }],
        },
        decisions: vec![record],
    };

    let outcome = dispatcher.dispatch(&batch)?;
    assert_eq!(outcome, agent_supervisor::run::WakeupOutcome::Sent);

    let req = server
        .requests()
        .first()
        .cloned()
        .ok_or("expected request")?;
    let body_text = String::from_utf8(req.body.clone())?;
    assert!(!body_text.contains(&secret_raw));
    assert_eq!(
        req.headers.get("authorization"),
        Some(&format!("Bearer {secret_raw}"))
    );

    for forbidden in [
        "acme-corp",
        "Acme Corp",
        "confidential",
        "payroll",
        "src/payroll.rs",
        "comment-secret-999",
        "bitbucket",
        "cursor-agent",
        "grok-4.7",
        "codexbar",
        "summary",
        "event_ids",
        "evaluations",
        "command",
    ] {
        assert!(!body_text.contains(forbidden));
        assert!(!req.raw_headers.contains(forbidden));
    }

    assert_minimal_payload_keys(&body_text, &decision_id)
}

struct LeakingTransport {
    error_text: String,
}

impl WebhookTransport for LeakingTransport {
    fn send(&self, _request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        Err(WebhookError::Transport {
            exit_code: Some(7),
            detail: self.error_text.clone(),
        })
    }
}

#[test]
fn url_validation_rejects_hostile_inputs_and_redacts_secrets_and_queries()
-> Result<(), Box<dyn Error>> {
    for valid in [
        "https://hooks.example.com/v1/routine",
        "https://hooks.example.com:8443/routine?token=opaque",
        "http://127.0.0.1:8080/hook",
        "http://localhost:8080/hook",
        "http://LOCALHOST/hook",
        "http://[::1]:8080/hook",
    ] {
        assert!(WebhookUrl::parse(valid).is_ok(), "expected valid: {valid}");
    }

    for hostile in [
        "",
        "http://hooks.example.com/hook",
        "http://localhost.evil.example/hook",
        "http://127.0.0.1.evil.example/hook",
        "http://evil.example?@127.0.0.1/hook",
        "https://user:pass@hooks.example.com/hook",
        "https://hooks.example.com:0/hook",
        "https://hooks.example.com:70000/hook",
        "https://hooks.example.com/hook\r\nX-Injected: 1",
        "https://hooks.example.com/hook with space",
        "https://hooks.example.com/\"quoted\"",
        "https://hooks.example.com/back\\slash",
        "file:///etc/passwd",
        "ftp://127.0.0.1/hook",
        "https://",
        "https://[::1/hook",
    ] {
        assert!(
            matches!(
                WebhookUrl::parse(hostile),
                Err(WebhookError::InvalidUrl { .. })
            ),
            "expected hostile URL rejection for `{hostile}`"
        );
    }

    for bad_secret in ["", "   ", "\t\n", "abc\ndef"] {
        assert!(
            matches!(
                WebhookSecret::parse(bad_secret),
                Err(WebhookError::InvalidConfig { .. })
            ),
            "expected invalid secret rejection"
        );
    }

    let secret_raw = ephemeral_test_key("redaction-check");
    let raw_url = "https://hooks.example.com/v1/routine?token=query-secret-777#frag";
    let config = WebhookConfig::new(
        WebhookUrl::parse(raw_url)?,
        WebhookSecret::parse(secret_raw.clone())?,
    );
    let debug_config = format!("{config:?}");
    let debug_secret = format!("{:?}", config.secret());
    let display_url = format!("{}", config.url());
    assert!(!debug_config.contains(&secret_raw));
    assert!(!debug_config.contains("query-secret-777"));
    assert!(!debug_secret.contains(&secret_raw));
    assert_eq!(display_url, "https://hooks.example.com/v1/routine");

    let leaking = LeakingTransport {
        error_text: format!("connect failed to {raw_url} with key {secret_raw}\r\n"),
    };
    let dispatcher = WebhookWakeupDispatcher::new(config, leaking);
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let event_id: agent_supervisor::state::EventId =
        "github:acme/service#42:comment=c-1".parse()?;
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?,
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![event_id],
        NonEmptyText::parse("Comment")?,
        t0.clone(),
    )?;
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: agent_supervisor::route::RouteDecision {
            agent: Agent::Codex,
            provider: Some(Provider::Codex),
            command: None,
            evaluations: Vec::new(),
        },
        decisions: vec![decision],
    };

    let Err(err) = dispatcher.dispatch(&batch) else {
        return Err("leaking transport must fail".into());
    };
    let err_msg = err.to_string();
    assert!(!err_msg.contains(&secret_raw));
    assert!(!err_msg.contains("query-secret-777"));
    assert!(err_msg.contains("[REDACTED]"));
    assert!(err_msg.contains("https://hooks.example.com/v1/routine"));

    assert_eq!(
        parse_http_status_code("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Created\r\n\r\n")?,
        201
    );
    assert!(matches!(
        parse_http_status_code("not-http"),
        Err(WebhookError::MalformedHttpResponse { .. })
    ));
    Ok(())
}

#[test]
fn env_dispatcher_enforces_mode_and_fails_closed_on_partial_config() -> Result<(), Box<dyn Error>> {
    let secret_raw = ephemeral_test_key("env-check");
    let dry = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::DryRun,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_URL_ENV => Some("not-even-a-url".to_owned()),
            _ => None,
        },
    )?;
    assert!(!dry.is_configured());

    let none_live = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |_| None,
    )?;
    assert!(!none_live.is_configured());

    let url_only = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_URL_ENV => Some("http://127.0.0.1:9000/hook".to_owned()),
            _ => None,
        },
    );
    assert!(matches!(url_only, Err(WebhookError::MissingSecret)));

    let secret_only = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_SECRET_ENV => Some(secret_raw.clone()),
            _ => None,
        },
    );
    assert!(matches!(secret_only, Err(WebhookError::MissingUrl)));

    let both = EnvWebhookDispatcher::from_env_for_mode_with(
        RunMode::Live,
        Duration::from_secs(5),
        |key| match key {
            WEBHOOK_URL_ENV => Some("http://127.0.0.1:9000/hook".to_owned()),
            WEBHOOK_SECRET_ENV => Some(secret_raw.clone()),
            _ => None,
        },
    )?;
    assert!(both.is_configured());
    Ok(())
}

mod support;

use support::write_executable;

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    fs::create_dir_all(&bin_dir)?;

    let config_dir = state_root.join(".config/agent-supervisor");
    fs::create_dir_all(&config_dir)?;
    fs::write(
        config_dir.join("sources.json"),
        serde_json::to_vec(&serde_json::json!({
            "planning": {"repositories": {
                "acme/service": {"policy": "trusted", "user": "work-bot"},
                "acme/web": {"policy": "trusted", "user": "work-bot"}
            }}
        }))?,
    )?;

    let gh_fixture_file = root.join("gh_body.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
    let cursor_usage_file = root.join("cursor_usage.json");
    let herdr_fixture_file = root.join("herdr_snapshot.json");

    fs::write(&herdr_fixture_file, HERDR_EMPTY_FIXTURE)?;
    let mut response: serde_json::Value = serde_json::from_str(GITHUB_COMPLETE_FIXTURE)?;
    for repository in response
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("data")?
        .values_mut()
    {
        if let Some(repository) = repository.as_object_mut() {
            repository.remove("issues");
        }
    }
    fs::write(&gh_fixture_file, serde_json::to_vec(&response)?)?;
    fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
    fs::write(&codex_guard_file, CODEX_GUARD_OK)?;
    let mut cursor_usage: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/codexbar/cursor_usage_ok.json"))?;
    *cursor_usage
        .pointer_mut("/0/usage/extraRateWindows/0/window/usedPercent")
        .ok_or("expected Grok Bot usage window")? = serde_json::json!(42.0);
    fs::write(&cursor_usage_file, serde_json::to_string(&cursor_usage)?)?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!("#!/bin/sh\ncat '{}'\n", herdr_fixture_file.display()),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\ncat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            gh_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ] && [ \"$3\" = \"cursor\" ]; then\n  cat '{}'\n  exit 0\nfi\nif [ \"$1\" = \"usage\" ]; then\n  cat '{}'\n  exit 0\nfi\nif [ \"$1\" = \"guard\" ]; then\n  cat '{}'\n  exit 0\nfi\nexit 1\n",
            cursor_usage_file.display(),
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    );
    Ok((state_root, gh_fixture_file, path_env))
}

fn run_cli_with_webhook(
    extra_args: &[&str],
    state_root: &Path,
    path_env: &str,
    webhook_url: Option<&str>,
    webhook_secret: Option<&str>,
) -> Result<std::process::Output, Box<dyn Error>> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"));
    cmd.arg("run")
        .args(extra_args)
        .args([
            "--repo",
            "acme/service",
            "--repo",
            "acme/web",
            "--state-dir",
        ])
        .arg(state_root)
        .env_clear()
        .env("HOME", state_root)
        .env("PATH", path_env);
    match webhook_url {
        Some(url) => {
            cmd.env(WEBHOOK_URL_ENV, url);
        }
        None => {
            cmd.env_remove(WEBHOOK_URL_ENV);
        }
    }
    match webhook_secret {
        Some(secret) => {
            cmd.env(WEBHOOK_SECRET_ENV, secret);
        }
        None => {
            cmd.env_remove(WEBHOOK_SECRET_ENV);
        }
    }
    Ok(cmd.output()?)
}

fn append_gh_comment(gh_fixture_file: &Path, comment_id: &str) -> Result<(), Box<dyn Error>> {
    let mut modified_gh: serde_json::Value = serde_json::from_slice(&fs::read(gh_fixture_file)?)?;
    let comments = modified_gh
        .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("expected comments array")?;
    comments.push(serde_json::json!({
        "id": comment_id,
        "author": { "login": "reviewer" },
        "createdAt": "2026-12-15T14:05:00Z",
        "updatedAt": "2026-12-15T14:05:00Z"
    }));
    fs::write(gh_fixture_file, serde_json::to_string(&modified_gh)?)?;
    Ok(())
}

#[test]
fn dry_run_simulates_without_calling_dispatcher_with_webhook_env_set() -> Result<(), Box<dyn Error>>
{
    if env::var_os("AGENT_SUPERVISOR_TEST_DRY_RUN_WEBHOOK").is_none() {
        let server = LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
        let output = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "dry_run_simulates_without_calling_dispatcher_with_webhook_env_set",
            ])
            .env("AGENT_SUPERVISOR_TEST_DRY_RUN_WEBHOOK", "1")
            .env(WEBHOOK_URL_ENV, server.url("/hook"))
            .env(WEBHOOK_SECRET_ENV, ephemeral_test_key("dry-run"))
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(server.requests().is_empty());
        return Ok(());
    }

    let tmp = TempDir::new("dry-run-configured-webhook")?;
    let store = StateStore::new(tmp.path(), RunMode::DryRun);
    let dispatcher =
        EnvWebhookDispatcher::from_env_for_mode(RunMode::Live, Duration::from_secs(5))?;
    assert!(dispatcher.is_configured());
    let t0 = ts("2026-12-15T14:00:00Z")?;
    let _ = run_pr_pass(&store, &t0, Vec::new(), Vec::new(), &dispatcher)?;
    let t1 = ts("2026-12-15T14:02:00Z")?;
    let report = run_pr_pass(
        &store,
        &t1,
        Vec::new(),
        vec![comment("dry-comment", "reviewer", &t1)?],
        &dispatcher,
    )?;
    assert_eq!(report.counters.wakeups, 1);
    assert_eq!(report.sent_decisions.len(), 1);
    assert_single_decision_status(&store, DecisionStatus::Sent)?;
    Ok(())
}

#[test]
fn cli_run_reads_webhook_secret_from_env_and_never_sends_in_dry_run() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("cli-webhook-e2e")?;
    let (state_root, gh_fixture_file, path_env) = setup_fake_cli_env(tmp.path())?;
    let secret_raw = ephemeral_test_key("cli-e2e");
    let server = LocalWebhookServer::start(vec![
        PlannedHttpResponse::status(500, "Internal Server Error", "{}"),
        PlannedHttpResponse::status(200, "OK", "{\"accepted\":true}"),
    ])?;
    let webhook_url = server.url("/bot/webhook");

    let missing_secret_out =
        run_cli_with_webhook(&[], &state_root, &path_env, Some(&webhook_url), None)?;
    assert_eq!(missing_secret_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_secret_out.stderr)
            .contains("AGENT_SUPERVISOR_WEBHOOK_SECRET")
    );

    let dry_run_out = run_cli_with_webhook(
        &["--dry-run", "--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(dry_run_out.status.success());
    assert!(server.requests().is_empty());

    let baseline_out = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(baseline_out.status.success());
    let baseline: RunReport = serde_json::from_slice(&baseline_out.stdout)?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert!(server.requests().is_empty());

    append_gh_comment(&gh_fixture_file, "IC_WEBHOOK_CLI_TEST")?;

    let pass2_out = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    let pass2_stdout = String::from_utf8_lossy(&pass2_out.stdout);
    let pass2_stderr = String::from_utf8_lossy(&pass2_out.stderr);
    assert!(!pass2_stdout.contains(&secret_raw));
    assert!(!pass2_stderr.contains(&secret_raw));

    if server.requests().is_empty() {
        assert!(pass2_out.status.success());
        let report2: RunReport = serde_json::from_slice(&pass2_out.stdout)?;
        assert_eq!(report2.counters.decisions_created, 1);
        assert!(report2.wakeup_deferral.is_some());
        return Ok(());
    }

    assert_eq!(pass2_out.status.code(), Some(1));
    assert!(pass2_stderr.contains("500"));
    assert_single_decision_status(
        &StateStore::new(&state_root, RunMode::Live),
        DecisionStatus::Pending,
    )?;

    let pass3_out = run_cli_with_webhook(
        &["--json"],
        &state_root,
        &path_env,
        Some(&webhook_url),
        Some(&secret_raw),
    )?;
    assert!(pass3_out.status.success());
    let report3: RunReport = serde_json::from_slice(&pass3_out.stdout)?;
    assert_eq!(report3.counters.wakeups, 1);
    assert_eq!(report3.sent_decisions.len(), 1);
    assert_eq!(server.requests().len(), 2);

    let accepted_req = server
        .requests()
        .get(1)
        .cloned()
        .ok_or("expected accepted request")?;
    assert_eq!(
        accepted_req.headers.get("authorization"),
        Some(&format!("Bearer {secret_raw}"))
    );
    assert!(!accepted_req.headers.contains_key("x-hub-signature-256"));
    Ok(())
}

#[test]
fn decision_attempt_and_last_claim_number_are_reflected_in_payload_metadata()
-> Result<(), Box<dyn Error>> {
    let t0 = ts("2026-12-15T10:00:00Z")?;
    let t1 = ts("2026-12-15T10:01:00Z")?;
    let t2 = ts("2026-12-15T10:02:00Z")?;
    let t3 = ts("2026-12-15T10:35:00Z")?;
    let event_id: agent_supervisor::state::EventId =
        "github:acme/service#42:comment=c-1".parse()?;
    let mut record = DecisionRecord::new_pending(
        DecisionId::parse("pr_comment-0123456789abcdef0123456789abcdef")?,
        DecisionKind::parse(KIND_PR_COMMENT)?,
        vec![event_id],
        NonEmptyText::parse("Comment")?,
        t0,
    )?;
    record.mark_sent(t1)?;
    let claim_one = NonZeroU64::new(1).ok_or("non-zero")?;
    record.mark_claimed(claim_one, t2)?;
    record.requeue_pending(t3.clone(), NonEmptyText::parse("expired lease")?)?;

    let batch = WakeupBatch {
        evaluated_at: t3,
        route: agent_supervisor::route::RouteDecision {
            agent: Agent::Codex,
            provider: Some(Provider::Codex),
            command: None,
            evaluations: Vec::new(),
        },
        decisions: vec![record],
    };

    let payload = WebhookPayload::from_batch(&batch)?;
    let meta = payload.decisions.first().ok_or("expected meta")?;
    assert_eq!(meta.attempt, 2);
    assert_eq!(meta.last_claim_number, Some(claim_one));
    Ok(())
}

fn relaunch_pending(store: &StateStore, at: &str) -> Result<(), Box<dyn Error>> {
    let state = store.load_state()?.ok_or("state")?;
    let pending = state.decisions().first().ok_or("pending")?.id();
    agent_supervisor::control::relaunch(store, pending, &ts(at)?)?;
    Ok(())
}
