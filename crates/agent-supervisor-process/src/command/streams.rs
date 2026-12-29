use std::{
    io::{self, ErrorKind, Read, Write},
    process::{Child, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use super::{ProcessError, StreamPolicy, process_group::kill_and_reap};

const READ_CHUNK_BYTES: usize = 8 * 1024;

pub(super) enum ReadOutcome {
    Bytes(Vec<u8>),
    TooLarge { limit_bytes: usize },
    Io(io::Error),
}

pub(super) fn stdio_for_policy(policy: StreamPolicy) -> Stdio {
    match policy {
        StreamPolicy::Discard => Stdio::null(),
        StreamPolicy::Truncate { .. } | StreamPolicy::Reject { .. } => Stdio::piped(),
    }
}

pub(super) fn overflow_limit(policy: StreamPolicy, overflowed: &AtomicBool) -> Option<usize> {
    match policy {
        StreamPolicy::Reject { max_bytes } if overflowed.load(Ordering::Acquire) => Some(max_bytes),
        StreamPolicy::Discard | StreamPolicy::Truncate { .. } | StreamPolicy::Reject { .. } => None,
    }
}

pub(super) fn attach_stream<R: Read + Send + 'static>(
    child: &mut Child,
    pipe: Option<R>,
    policy: StreamPolicy,
    overflowed: &Arc<AtomicBool>,
    missing_message: &'static str,
) -> Result<Option<mpsc::Receiver<ReadOutcome>>, ProcessError> {
    if matches!(policy, StreamPolicy::Discard) {
        return Ok(None);
    }
    let Some(reader) = pipe else {
        kill_and_reap(child);
        return Err(ProcessError::Io(io::Error::other(missing_message)));
    };
    Ok(Some(spawn_bounded_reader(
        reader,
        policy,
        Arc::clone(overflowed),
    )))
}

pub(super) fn attach_stdin(
    child: &mut Child,
    stdin: Option<&[u8]>,
) -> Result<Option<mpsc::Receiver<io::Result<()>>>, ProcessError> {
    let Some(payload) = stdin else {
        return Ok(None);
    };
    let Some(mut pipe) = child.stdin.take() else {
        kill_and_reap(child);
        return Err(ProcessError::Io(io::Error::other(
            "child stdin pipe unavailable",
        )));
    };
    let input = payload.to_vec();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = match pipe.write_all(&input) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
            Err(err) => Err(err),
        };
        drop(pipe);
        let _ = tx.send(result);
    });
    Ok(Some(rx))
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    policy: StreamPolicy,
    overflowed: Arc<AtomicBool>,
) -> mpsc::Receiver<ReadOutcome> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let outcome = read_bounded(&mut reader, policy, &overflowed);
        let _ = tx.send(outcome);
    });
    rx
}

fn read_bounded<R: Read>(
    reader: &mut R,
    policy: StreamPolicy,
    overflowed: &AtomicBool,
) -> ReadOutcome {
    let (limit, reject_on_overflow) = match policy {
        StreamPolicy::Discard => return ReadOutcome::Bytes(Vec::new()),
        StreamPolicy::Truncate { max_bytes } => (max_bytes, false),
        StreamPolicy::Reject { max_bytes } => (max_bytes, true),
    };
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return ReadOutcome::Bytes(bytes),
            Ok(count) => {
                let Some(slice) = chunk.get(..count) else {
                    return ReadOutcome::Bytes(bytes);
                };
                let remaining = limit.saturating_sub(bytes.len());
                if slice.len() > remaining {
                    if reject_on_overflow {
                        overflowed.store(true, Ordering::Release);
                        return ReadOutcome::TooLarge { limit_bytes: limit };
                    }
                    if let Some(prefix) = slice.get(..remaining) {
                        bytes.extend_from_slice(prefix);
                    }
                } else {
                    bytes.extend_from_slice(slice);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return ReadOutcome::Io(err),
        }
    }
}

pub(super) fn receive_stdin(
    rx: &mpsc::Receiver<io::Result<()>>,
    deadline: Instant,
    timeout: Duration,
) -> Result<(), ProcessError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(ProcessError::StdinWrite(err)),
        Err(RecvTimeoutError::Timeout) => Err(ProcessError::TimedOut { timeout }),
        Err(RecvTimeoutError::Disconnected) => Err(ProcessError::Io(io::Error::new(
            ErrorKind::BrokenPipe,
            "stdin writer thread disconnected",
        ))),
    }
}

pub(super) fn receive_stream(
    rx: &mpsc::Receiver<ReadOutcome>,
    deadline: Instant,
    timeout: Duration,
) -> Result<Vec<u8>, ProcessError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(ReadOutcome::Bytes(bytes)) => Ok(bytes),
        Ok(ReadOutcome::TooLarge { limit_bytes }) => {
            Err(ProcessError::OutputTooLarge { limit_bytes })
        }
        Ok(ReadOutcome::Io(err)) => Err(ProcessError::Io(err)),
        Err(RecvTimeoutError::Timeout) => Err(ProcessError::TimedOut { timeout }),
        Err(RecvTimeoutError::Disconnected) => Err(ProcessError::Io(io::Error::new(
            ErrorKind::BrokenPipe,
            "subprocess output reader disconnected",
        ))),
    }
}
