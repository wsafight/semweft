use anyhow::{Context, Result, bail};
use std::{
    fs::File,
    io::{Read, Seek},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_SPOOL_STREAM_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SPOOL_TOTAL_BYTES: u64 = 96 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct OutputLimits {
    stream_bytes: u64,
    total_bytes: u64,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            stream_bytes: MAX_SPOOL_STREAM_BYTES,
            total_bytes: MAX_SPOOL_TOTAL_BYTES,
        }
    }
}

/// Commands managed here must be spawned in their own process group on Unix.
pub(crate) fn terminate_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn output(command: &mut Command, deadline: Instant) -> Result<Output> {
    output_cancellable(command, deadline, || false)?.context("cancelled: external tool cancelled")
}

fn check_spool_limits(stdout: &File, stderr: &File, limits: OutputLimits) -> Result<()> {
    let stdout_bytes = stdout.metadata()?.len();
    let stderr_bytes = stderr.metadata()?.len();
    if stdout_bytes > limits.stream_bytes || stderr_bytes > limits.stream_bytes {
        bail!(
            "indexer_unavailable: external tool output exceeded the per-stream limit of {} bytes",
            limits.stream_bytes
        );
    }
    if stdout_bytes.saturating_add(stderr_bytes) > limits.total_bytes {
        bail!(
            "indexer_unavailable: external tool output exceeded the combined limit of {} bytes",
            limits.total_bytes
        );
    }
    Ok(())
}

fn read_spool(
    mut file: &File,
    limit: u64,
    stream: &str,
    deadline: Instant,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Option<Vec<u8>>> {
    file.rewind()?;
    // Never trust a spool length observed by the polling loop: the child may
    // have exited or written more between that observation and this read.
    let mut bounded = file.take(limit.saturating_add(1));
    let mut bytes = Vec::new();
    let mut chunk = [0; READ_CHUNK_BYTES];
    loop {
        crate::query::check_cancelled()?;
        if cancelled() {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            bail!("timeout: external tool output read exceeded query deadline");
        }
        let read = bounded.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    if bytes.len() as u64 > limit {
        bail!(
            "indexer_unavailable: external tool {stream} exceeded the readback limit of {limit} bytes"
        );
    }
    Ok(Some(bytes))
}

/// Spool both streams to files so inherited pipes cannot block cancellation.
pub fn output_cancellable(
    command: &mut Command,
    deadline: Instant,
    cancelled: impl FnMut() -> bool,
) -> Result<Option<Output>> {
    output_cancellable_limited(command, deadline, cancelled, OutputLimits::default())
}

fn output_cancellable_limited(
    command: &mut Command,
    deadline: Instant,
    mut cancelled: impl FnMut() -> bool,
    limits: OutputLimits,
) -> Result<Option<Output>> {
    let deadline = crate::query::bound_deadline(deadline);
    crate::query::check_cancelled()?;
    if cancelled() {
        return Ok(None);
    }
    if Instant::now() >= deadline {
        bail!("timeout: external tool exceeded query deadline");
    }
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?))
        .spawn()
        .context("indexer_unavailable: cannot start external tool")?;
    let status = loop {
        let request_cancelled = crate::query::check_cancelled().is_err();
        let shared_cancelled = cancelled();
        if request_cancelled || shared_cancelled || Instant::now() >= deadline {
            terminate_tree(&mut child);
            crate::query::check_cancelled()?;
            if shared_cancelled {
                return Ok(None);
            }
            bail!("timeout: external tool exceeded query deadline");
        }
        if let Err(error) = check_spool_limits(&stdout, &stderr, limits) {
            terminate_tree(&mut child);
            return Err(error);
        }
        if let Some(status) = child.try_wait()? {
            // tempfile spools deliberately avoid pipe EOF, but that also means a
            // background descendant can outlive its leader and keep writing.
            // Reap the original process group on every normal leader exit too,
            // while retaining the leader's real status for the Output contract.
            // Windows taskkill remains best-effort after leader exit; Unix uses
            // the process group created at spawn and does not depend on a live
            // parent for tree discovery.
            terminate_tree(&mut child);
            // A short-lived process can produce an excessive spool and exit
            // between two polling iterations, so success is not an exemption.
            check_spool_limits(&stdout, &stderr, limits)?;
            break status;
        }
        thread::sleep(
            Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
        );
    };
    let Some(out) = read_spool(
        &stdout,
        limits.stream_bytes,
        "stdout",
        deadline,
        &mut cancelled,
    )?
    else {
        return Ok(None);
    };
    let Some(err) = read_spool(
        &stderr,
        limits.stream_bytes,
        "stderr",
        deadline,
        &mut cancelled,
    )?
    else {
        return Ok(None);
    };
    if (out.len() as u64).saturating_add(err.len() as u64) > limits.total_bytes {
        bail!(
            "indexer_unavailable: external tool output exceeded the combined readback limit of {} bytes",
            limits.total_bytes
        );
    }
    crate::query::check_cancelled()?;
    if cancelled() {
        return Ok(None);
    }
    if Instant::now() >= deadline {
        bail!("timeout: external tool output read exceeded query deadline");
    }
    Ok(Some(Output {
        status,
        stdout: out,
        stderr: err,
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn pre_cancelled_commands_are_not_spawned() {
        assert!(
            output_cancellable(
                &mut Command::new("/semweft-fixture-nonexistent-executable"),
                Instant::now() + Duration::from_secs(5),
                || true,
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn expired_commands_are_not_spawned() {
        let error = output(
            &mut Command::new("/semweft-fixture-nonexistent-executable"),
            Instant::now() - Duration::from_millis(1),
        )
        .unwrap_err();
        assert!(error.to_string().starts_with("timeout:"), "{error:#}");
    }

    #[test]
    fn command_output_preserves_stdout_stderr_and_failure_status() {
        let output = output(
            Command::new("sh").args(["-c", "printf 'output'; printf 'failure' >&2; exit 7"]),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, b"output");
        assert_eq!(output.stderr, b"failure");
    }

    #[test]
    fn large_output_on_both_streams_does_not_block() {
        let output = output(
            Command::new("sh").args([
                "-c",
                "head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2",
            ]),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 262144);
        assert_eq!(output.stderr.len(), 262144);
    }

    #[test]
    fn normal_exit_with_oversized_output_is_rejected() {
        let error = output_cancellable_limited(
            Command::new("sh").args(["-c", "head -c 4096 /dev/zero"]),
            Instant::now() + Duration::from_secs(5),
            || false,
            OutputLimits {
                stream_bytes: 1024,
                total_bytes: 8192,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("per-stream limit"), "{error:#}");
    }

    #[test]
    fn combined_output_limit_covers_streams_individually_below_their_cap() {
        let error = output_cancellable_limited(
            Command::new("sh").args(["-c", "head -c 2048 /dev/zero; head -c 2048 /dev/zero >&2"]),
            Instant::now() + Duration::from_secs(5),
            || false,
            OutputLimits {
                stream_bytes: 2048,
                total_bytes: 3072,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("combined limit"), "{error:#}");
    }

    #[test]
    fn continuous_output_is_killed_when_the_spool_limit_is_exceeded() {
        let started = Instant::now();
        let error = output_cancellable_limited(
            Command::new("sh").args(["-c", "yes continuous-output & wait"]),
            started + Duration::from_secs(5),
            || false,
            OutputLimits {
                stream_bytes: 16 * 1024,
                total_bytes: 32 * 1024,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("output exceeded"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn normal_leader_exit_reaps_background_descendants_and_preserves_output() {
        let temp = tempfile::tempdir().unwrap();
        let escaped = temp.path().join("escaped");
        let output = output(
            Command::new("sh").current_dir(temp.path()).args([
                "-c",
                "(sleep 0.3; touch escaped; yes orphan-output) & printf 'output'; printf 'failure' >&2; exit 7",
            ]),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, b"output");
        assert_eq!(output.stderr, b"failure");
        std::thread::sleep(Duration::from_millis(450));
        assert!(!escaped.exists());
    }

    #[test]
    fn cancellation_stops_running_process_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let started = temp.path().join("started");
        let escaped = temp.path().join("escaped");
        let output = output_cancellable(
            Command::new("sh")
                .current_dir(temp.path())
                .args(["-c", "(touch started; sleep 0.3; touch escaped) & sleep 30"]),
            Instant::now() + Duration::from_secs(5),
            || started.exists(),
        )
        .unwrap();
        assert!(output.is_none());
        std::thread::sleep(Duration::from_millis(400));
        assert!(!escaped.exists());
    }

    #[test]
    fn missing_executable_reports_startup_failure() {
        let error = output(
            &mut Command::new("/semweft-fixture-nonexistent-executable"),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(error.to_string().starts_with("indexer_unavailable:"));
    }

    #[test]
    fn timeout_and_shared_cancellation_stop_process_trees() {
        let started = Instant::now();
        let error = output(
            Command::new("sh").args(["-c", "sleep 30 & wait"]),
            started + Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(error.to_string().starts_with("timeout:"));
        assert!(started.elapsed() < Duration::from_secs(2));
        let output = output_cancellable(
            Command::new("sh").args(["-c", "sleep 30 & wait"]),
            Instant::now() + Duration::from_secs(5),
            || true,
        )
        .unwrap();
        assert!(output.is_none());
    }
}
