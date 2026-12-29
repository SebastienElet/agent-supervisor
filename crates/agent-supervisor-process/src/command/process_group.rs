#[cfg(not(unix))]
use std::process::{Child, Command};

#[cfg(unix)]
pub(super) use unix::{configure_process_group, kill_and_reap, terminate_process_group};

#[cfg(not(unix))]
pub(super) const fn configure_process_group(_command: &mut Command) {}

#[cfg(not(unix))]
pub(super) fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
pub(super) const fn terminate_process_group(_pgid: u32) {}

#[cfg(unix)]
mod unix {
    use std::{
        io::{self, ErrorKind},
        os::unix::process::CommandExt,
        process::{Child, Command, ExitStatus, Stdio},
        thread,
        time::{Duration, Instant},
    };

    const TERM_GRACE_PERIOD: Duration = Duration::from_millis(150);
    const KILL_WAIT_TIMEOUT: Duration = Duration::from_millis(500);
    const POLL_INTERVAL: Duration = Duration::from_millis(10);

    #[derive(Clone, Copy)]
    enum Signal {
        Probe,
        Term,
        Kill,
    }

    impl Signal {
        const fn as_arg(self) -> &'static str {
            match self {
                Self::Probe => "-0",
                Self::Term => "-TERM",
                Self::Kill => "-KILL",
            }
        }
    }

    pub(crate) fn configure_process_group(command: &mut Command) {
        command.process_group(0);
    }

    pub(crate) fn kill_and_reap(child: &mut Child) {
        let pgid = child.id();
        let term_sent = signal_process_group(pgid, Signal::Term);
        let mut reaped = false;

        if term_sent {
            let started = Instant::now();
            loop {
                if !reaped {
                    match child.try_wait() {
                        Ok(Some(_)) => reaped = true,
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
                if reaped && !process_group_exists(pgid) {
                    return;
                }
                let elapsed = started.elapsed();
                if elapsed >= TERM_GRACE_PERIOD {
                    break;
                }
                let remaining = TERM_GRACE_PERIOD.saturating_sub(elapsed);
                thread::sleep(remaining.min(POLL_INTERVAL));
            }
        }

        let _ = signal_process_group(pgid, Signal::Kill);
        if !reaped {
            let _ = child.kill();
            reaped = wait_for_child_bounded(child, KILL_WAIT_TIMEOUT);
        }
        if reaped {
            let _ = wait_for_group_exit_bounded(pgid, KILL_WAIT_TIMEOUT);
        }
    }

    pub(crate) fn terminate_process_group(pgid: u32) {
        if !process_group_exists(pgid) {
            return;
        }
        if signal_process_group(pgid, Signal::Term)
            && wait_for_group_exit_bounded(pgid, TERM_GRACE_PERIOD)
        {
            return;
        }
        let _ = signal_process_group(pgid, Signal::Kill);
        let _ = wait_for_group_exit_bounded(pgid, KILL_WAIT_TIMEOUT);
    }

    fn wait_for_child_bounded(child: &mut Child, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) => {}
                Err(_) => return false,
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return false;
            }
            let remaining = timeout.saturating_sub(elapsed);
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }

    fn wait_for_group_exit_bounded(pgid: u32, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            if !process_group_exists(pgid) {
                return true;
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return false;
            }
            let remaining = timeout.saturating_sub(elapsed);
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }

    fn process_group_exists(pgid: u32) -> bool {
        signal_process_group(pgid, Signal::Probe)
    }

    fn signal_process_group(pgid: u32, signal: Signal) -> bool {
        if pgid <= 1 {
            return false;
        }
        invoke_kill(pgid, signal).is_ok_and(|status| status.success())
    }

    fn invoke_kill(pgid: u32, signal: Signal) -> io::Result<ExitStatus> {
        let target = format!("-{pgid}");
        let args = [signal.as_arg(), "--", &target];
        match run_kill_binary("/bin/kill", &args) {
            Err(err) if err.kind() == ErrorKind::NotFound => run_kill_binary("kill", &args),
            result => result,
        }
    }

    fn run_kill_binary(program: &str, args: &[&str]) -> io::Result<ExitStatus> {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    }
}
