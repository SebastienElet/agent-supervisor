use std::{
    env,
    error::Error,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use agent_supervisor_runtime::run::RunReport;

use super::{PHASE_ENV, ROOT_ENV};

const TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Helper {
    pub child: Child,
    messages: Receiver<String>,
}

impl Helper {
    pub(super) fn spawn(root: &Path, phase: &str) -> Result<Self, Box<dyn Error>> {
        let mut child = Command::new(env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "issue_017::restart_subprocess",
                "--nocapture",
            ])
            .env(ROOT_ENV, root)
            .env(PHASE_ENV, phase)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("missing helper stdout")?;
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(message) = line.strip_prefix("ISSUE_017:")
                    && sender.send(message.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self { child, messages })
    }

    pub(super) fn message(&self) -> Result<String, Box<dyn Error>> {
        Ok(self.messages.recv_timeout(TIMEOUT)?)
    }

    pub(super) fn report(&mut self) -> Result<RunReport, Box<dyn Error>> {
        let message = self.message()?;
        let report = serde_json::from_str(
            message
                .strip_prefix("REPORT:")
                .ok_or("missing run report")?,
        )?;
        assert!(self.wait()?.success());
        Ok(report)
    }

    pub(super) fn wait(&mut self) -> Result<ExitStatus, Box<dyn Error>> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err("helper did not exit within timeout".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
