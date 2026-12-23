use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use super::BitbucketError;

const MAX_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;

pub trait BktTransport {
    /// # Errors
    /// Returns an error when the read-only request fails or does not finish within its timeout.
    fn get(&self, path: &str) -> Result<String, BitbucketError>;
}

#[derive(Debug, Clone)]
pub struct BktCliTransport {
    binary: PathBuf,
    timeout: Duration,
    context: Option<String>,
}

impl BktCliTransport {
    #[must_use]
    pub fn new(timeout: Duration, context: Option<String>) -> Self {
        Self {
            binary: PathBuf::from("bkt"),
            timeout,
            context,
        }
    }

    #[must_use]
    pub const fn with_binary(binary: PathBuf, timeout: Duration, context: Option<String>) -> Self {
        Self {
            binary,
            timeout,
            context,
        }
    }
}

impl BktTransport for BktCliTransport {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or_else(|| BitbucketError::Transport("timeout exceeds clock range".to_owned()))?;
        let mut command = Command::new(&self.binary);
        command.args(["api", path, "--method", "GET"]);
        if let Some(context) = &self.context {
            command.args(["--context", context]);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| BitbucketError::Transport(error.to_string()))?;
        let stdout = read_pipe(child.stdout.take());
        let stderr = read_pipe(child.stderr.take());
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(BitbucketError::Transport(match result {
                        Err(error) => error.to_string(),
                        Ok(_) => "request timed out".to_owned(),
                    }));
                }
            }
        };
        let stdout = receive(&stdout, deadline)?;
        let _stderr = receive(&stderr, deadline)?;
        if !status.success() {
            return Err(BitbucketError::Transport(format!(
                "bkt exited with status {status}"
            )));
        }
        String::from_utf8(stdout)
            .map_err(|_| BitbucketError::Transport("stdout is not UTF-8".to_owned()))
    }
}

fn read_pipe(
    reader: Option<impl Read + Send + 'static>,
) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = reader
            .ok_or_else(|| std::io::Error::other("missing command output pipe"))
            .and_then(|reader| {
                let mut bytes = Vec::new();
                reader.take(MAX_OUTPUT_BYTES + 1).read_to_end(&mut bytes)?;
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OUTPUT_BYTES {
                    return Err(std::io::Error::other("command output exceeds 16 MiB"));
                }
                Ok(bytes)
            });
        let _ = sender.send(result);
    });
    receiver
}

fn receive(
    receiver: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    deadline: Instant,
) -> Result<Vec<u8>, BitbucketError> {
    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|error| BitbucketError::Transport(format!("output did not finish: {error}")))?
        .map_err(|error| BitbucketError::Transport(error.to_string()))
}
