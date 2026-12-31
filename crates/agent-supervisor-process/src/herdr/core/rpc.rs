use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;

use super::{super::HerdrError, model::CoreListResult};

const TERMINAL_LIST_REQUEST: &[u8] =
    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"terminal.list\",\"params\":{}}\n";

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcError {
    #[serde(default)]
    message: String,
}

enum LineReadOutcome {
    Line(Vec<u8>),
    TooLarge,
    Io(io::Error),
}

pub(super) fn list_terminals_via_connect(
    hc_program: &Path,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<CoreListResult, HerdrError> {
    let mut child = Command::new(hc_program)
        .arg("connect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| HerdrError::SpawnFailed {
            program: hc_program.to_path_buf(),
            source,
        })?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| HerdrError::Io(io::Error::other("hc connect stdin unavailable")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HerdrError::Io(io::Error::other("hc connect stdout unavailable")))?;
    let stderr = child.stderr.take();

    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let outcome = read_bounded_line(stdout, max_output_bytes);
        let _ = tx.send(outcome);
    });

    if let Err(err) = stdin
        .write_all(TERMINAL_LIST_REQUEST)
        .and_then(|()| stdin.flush())
    {
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader.join();
        return Err(HerdrError::Io(err));
    }

    // hc connect requires stdin to remain open until the JSON-RPC response line arrives.
    let read_result = rx.recv_timeout(timeout);
    drop(stdin);

    let line = match read_result {
        Ok(LineReadOutcome::Line(bytes)) => bytes,
        Ok(LineReadOutcome::TooLarge) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(HerdrError::OutputTooLarge {
                limit: max_output_bytes,
            });
        }
        Ok(LineReadOutcome::Io(source)) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(HerdrError::Io(source));
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(HerdrError::TimedOut { timeout });
        }
    };

    let status_code = finish_child(&mut child, timeout.min(Duration::from_millis(500)));
    let _ = reader.join();

    if line.is_empty() {
        let stderr_text = read_stderr(stderr);
        if status_code != Some(0) {
            return Err(HerdrError::CommandFailed {
                status_code,
                stderr: stderr_text,
            });
        }
        return Err(HerdrError::EmptySnapshot);
    }

    let response: JsonRpcResponse =
        serde_json::from_slice(&line).map_err(HerdrError::InvalidJson)?;
    if let Some(rpc_error) = response.error {
        return Err(HerdrError::CommandFailed {
            status_code: Some(1),
            stderr: rpc_error.message,
        });
    }
    let result_value = response.result.ok_or(HerdrError::EmptySnapshot)?;
    let mut list: CoreListResult =
        serde_json::from_value(result_value).map_err(HerdrError::InvalidJson)?;
    list.terminals
        .retain(|terminal| !terminal.address.contains('/'));
    Ok(list)
}

fn read_bounded_line(stdout: impl Read, max_bytes: usize) -> LineReadOutcome {
    let mut reader = BufReader::new(stdout.take(u64::try_from(max_bytes).unwrap_or(u64::MAX) + 1));
    let mut buf = Vec::new();
    match reader.read_until(b'\n', &mut buf) {
        Ok(_) if buf.len() > max_bytes => LineReadOutcome::TooLarge,
        Ok(_) => LineReadOutcome::Line(buf),
        Err(err) => LineReadOutcome::Io(err),
    }
}

fn finish_child(child: &mut std::process::Child, grace: Duration) -> Option<i32> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                return child.wait().ok().and_then(|status| status.code());
            }
        }
    }
}

fn read_stderr(stderr: Option<std::process::ChildStderr>) -> String {
    let Some(mut pipe) = stderr else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.by_ref().take(64 * 1024).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_owned()
}
